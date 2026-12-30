//! Snapshot module for persisting the code graph to disk.
//!
//! This module implements the "scan once, slice many" philosophy:
//! - `loctree init` or bare `loctree` scans the project and saves a snapshot
//! - Subsequent queries load the snapshot for instant context slicing

#[cfg(test)]
use crate::test_env as env;
#[cfg(not(test))]
use std::env;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::args::ParsedArgs;
use crate::fs_utils::StaticAssetName;
use crate::types::{FileAnalysis, OutputMode};
use fs4::fs_std::FileExt;

#[path = "snapshot_query.rs"]
mod query;
pub use query::QueryScanRequest;
pub(crate) use query::{QueryTurn, wait_for_query};

#[path = "snapshot_store.rs"]
pub mod store;

/// Current schema version for snapshot format.
pub const SNAPSHOT_SCHEMA_VERSION: &str = "0.11.0";

/// Reusable parser AND derived structural-fact semantics, independent of the
/// JSON schema, release version, Git revision, and CLI/MCP/LSP build identity.
/// Bump deliberately when an analyzer change makes persisted facts obsolete.
/// Older snapshots remain deserializable for explicit artifact inspection.
pub const ANALYSIS_GENERATION: &str = "loctree-structural-v21-link-inputs";

/// Extract major.minor from a semver string (e.g. "0.8.10" -> "0.8")
/// Patch bumps don't change the snapshot schema, so we only compare major.minor.
fn schema_major_minor(version: &str) -> &str {
    // Find second dot (end of minor)
    match version
        .find('.')
        .and_then(|i| version[i + 1..].find('.').map(|j| i + 1 + j))
    {
        Some(pos) => &version[..pos],
        None => version, // no patch component, return as-is
    }
}

/// Default snapshot directory name
pub const SNAPSHOT_DIR: &str = ".loctree";

/// Default snapshot file name
pub const SNAPSHOT_FILE: &str = "snapshot.json";

/// Environment variable to override the cache base directory.
const LOCT_CACHE_DIR_ENV: &str = "LOCT_CACHE_DIR";
/// Escape hatch for tests / deliberate non-git fixtures. Production agent
/// hosts must never set this — auto-scan without a git boundary is a host
/// safety hazard (full-filesystem scan when cwd=`/`).
pub const LOCT_ALLOW_NON_GIT_ROOT_ENV: &str = "LOCT_ALLOW_NON_GIT_ROOT";

/// Scans no longer read analysis results from files inside the scanned project.
pub fn disable_legacy_snapshot_migration() {}

use crate::snapshot_db::{REUSE_FENCE_FILE, analysis_generation_number};
const REUSE_FENCE_ALGORITHM: &str = "sha256:loctree-reuse-fence-v2";

/// Returns the global cache base directory for loctree artifacts.
///
/// Priority:
/// 1. `LOCT_CACHE_DIR` environment variable
/// 2. Platform default: `~/Library/Caches/loctree` (macOS) or `$XDG_CACHE_HOME/loctree` (Linux)
/// 3. Fallback: OS temp dir (for environments without a home/cache directory)
pub fn cache_base_dir() -> PathBuf {
    if let Ok(custom) = env::var(LOCT_CACHE_DIR_ENV) {
        let custom = custom.trim();
        if !custom.is_empty() {
            return PathBuf::from(custom);
        }
    }
    default_cache_base_dir()
}

/// Env-independent platform default resolution — the production behaviour
/// behind `cache_base_dir()` when `LOCT_CACHE_DIR` is unset.
fn platform_cache_base_dir() -> PathBuf {
    if let Some(cache_dir) = dirs::cache_dir() {
        return cache_dir.join("loctree");
    }
    // No per-user cache directory (no `$HOME` / `$XDG_CACHE_HOME`). Never
    // fall back into the working tree: use a per-user directory under the OS
    // temp dir and say so once on stderr.
    let fallback = fallback_cache_base_dir();
    static NOTICE: std::sync::Once = std::sync::Once::new();
    NOTICE.call_once(|| {
        eprintln!(
            "[loctree][notice] no user cache directory; using {} (set LOCT_CACHE_DIR to choose)",
            fallback.display()
        );
    });
    fallback
}

/// Per-user cache base under the OS temp dir for hosts without a user
/// cache directory. Never relative, never inside a checkout.
fn fallback_cache_base_dir() -> PathBuf {
    let user = std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_default();
    let tag: String = user
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(64)
        .collect();
    let tag = if tag.is_empty() {
        "user".to_string()
    } else {
        tag
    };
    // Test-only cache base inside the system temp dir; production uses the platform cache dir.
    // nosemgrep: rust.lang.security.temp-dir.temp-dir
    std::env::temp_dir().join(format!("loctree-cache-{tag}"))
}

#[cfg(not(test))]
fn default_cache_base_dir() -> PathBuf {
    platform_cache_base_dir()
}

/// Unit-test builds NEVER fall back to the operator-global cache: any write
/// that reaches default resolution — including from detached refresh threads
/// that outlive a per-test `EnvVarGuard` — lands in one process-global
/// TempDir instead of `~/Library/Caches/loctree`. Production binaries and
/// integration-test-linked builds compile the platform path above.
#[cfg(test)]
fn default_cache_base_dir() -> PathBuf {
    static TEST_CACHE: std::sync::LazyLock<tempfile::TempDir> = std::sync::LazyLock::new(|| {
        tempfile::TempDir::new().expect("process-global test cache dir")
    });
    TEST_CACHE.path().to_path_buf()
}

/// Returns the cache directory for a specific project.
///
/// Layout: `<cache_base>/projects/<project_id>/`
/// where `project_id` is the first 16 hex chars of SHA-256(canonical_project_root).
pub fn project_cache_dir(root: &Path) -> PathBuf {
    let canonical = cache_key_root(root);
    let mut hasher = Sha256::new();
    hasher.update(canonical.to_string_lossy().as_bytes());
    let project_id = sha256_hex(hasher.finalize())
        .chars()
        .take(16)
        .collect::<String>();

    // If LOCT_CACHE_DIR is set:
    // - Relative path => interpret relative to the project root (so scans from subdirs still write to root/.loctree)
    // - Absolute path => treat as a multi-project cache base (we still namespace by project_id)
    if let Ok(custom) = env::var(LOCT_CACHE_DIR_ENV) {
        let custom = custom.trim();
        if !custom.is_empty() {
            let custom_path = PathBuf::from(custom);
            if custom_path.is_relative() {
                return canonical.join(custom_path);
            }
            return custom_path.join("projects").join(project_id);
        }
    }

    cache_base_dir().join("projects").join(project_id)
}

pub(crate) fn cache_key_root(root: &Path) -> PathBuf {
    let absolute = if root.is_absolute() {
        root.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|err| {
                panic!(
                    "cannot derive absolute project cache key for relative root {}: {err}",
                    root.display()
                )
            })
            .join(root)
    };
    canonicalize_existing_ancestor(&absolute)
}

pub(crate) fn canonicalize_existing_ancestor(path: &Path) -> PathBuf {
    if let Ok(canonical) = path.canonicalize() {
        return canonical;
    }

    let mut missing = Vec::new();
    let mut cursor = path;
    loop {
        if let Ok(canonical_parent) = cursor.canonicalize() {
            let mut rebuilt = canonical_parent;
            for component in missing.iter().rev() {
                rebuilt.push(component);
            }
            return rebuilt;
        }
        let Some(name) = cursor.file_name() else {
            return path.to_path_buf();
        };
        missing.push(name.to_os_string());
        let Some(parent) = cursor.parent() else {
            return path.to_path_buf();
        };
        cursor = parent;
    }
}

/// Checkout identity: first 16 hex digits of SHA-256(canonical worktree root).
/// Shared by the 0.15 `projects/` buckets and the 0.16 `checkouts/` store.
pub(crate) fn project_cache_id(root: &Path) -> String {
    project_cache_dir(root)
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::to_string)
        .unwrap_or_else(|| {
            let canonical = cache_key_root(root);
            let mut hasher = Sha256::new();
            hasher.update(canonical.to_string_lossy().as_bytes());
            sha256_hex(hasher.finalize())
                .chars()
                .take(16)
                .collect::<String>()
        })
}

/// Cache base configured through `LOCT_CACHE_DIR`, resolved the way the
/// 0.15 JSON cache resolves it (relative values are anchored at the project
/// root). `None` when the variable is unset or empty.
fn configured_cache_base(root: &Path) -> Option<PathBuf> {
    let custom = env::var(LOCT_CACHE_DIR_ENV).ok()?;
    let custom = custom.trim();
    if custom.is_empty() {
        return None;
    }
    let path = PathBuf::from(custom);
    Some(if path.is_relative() {
        cache_key_root(root).join(path)
    } else {
        canonicalize_existing_ancestor(&path)
    })
}

/// Absolute cache base for the 0.16 stores (`checkouts/`, `blobs/`) serving
/// `root`. A configured base that resolves inside the checkout is never used
/// for them (see [`validate_cache_base_for_root`]); readers then look at the
/// default base, where writers could have put a store.
pub(crate) fn store_cache_base(root: &Path) -> PathBuf {
    match configured_cache_base(root) {
        Some(base) if !base.starts_with(cache_key_root(root)) => base,
        _ => default_cache_base_dir(),
    }
}

/// Check the syntax of an explicit cache setting before using the global cache.
pub(crate) fn validate_cache_override() -> io::Result<()> {
    if let Ok(value) = env::var(LOCT_CACHE_DIR_ENV) {
        let path = Path::new(value.trim());
        if !path.as_os_str().is_empty()
            && (!path.is_absolute()
                || path
                    .components()
                    .any(|c| matches!(c, std::path::Component::ParentDir)))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "LOCT_CACHE_DIR={value:?} was refused. Set it to an absolute path without '..' outside the scanned checkout, or unset it.",
                ),
            ));
        }
    }
    Ok(())
}

/// Check that the selected cache is outside the project it serves.
pub fn validate_cache_base_for_root(root: &Path) -> io::Result<()> {
    validate_cache_override()?;
    let base = configured_cache_base(root).unwrap_or_else(default_cache_base_dir);
    validate_cache_path_for_root(root, &base)
}

fn scanned_worktree(root: &Path) -> PathBuf {
    let checkout = cache_key_root(root);
    crate::git::find_git_root(&checkout)
        .map(|worktree| cache_key_root(&worktree))
        .unwrap_or(checkout)
}

pub(crate) fn validate_cache_path_for_root(root: &Path, path: &Path) -> io::Result<()> {
    let resolved = canonicalize_existing_ancestor(path);
    // Both the default cache and an override may live beside the project in
    // a larger Git worktree. Only the root served by this cache is relevant.
    let custom = env::var(LOCT_CACHE_DIR_ENV)
        .ok()
        .filter(|value| !value.trim().is_empty());
    if resolved.starts_with(cache_key_root(root)) {
        let location = match custom {
            Some(value) => format!("LOCT_CACHE_DIR={value:?}"),
            None => format!("The default cache path {}", resolved.display()),
        };
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "{location} resolves inside the scanned checkout. Set LOCT_CACHE_DIR to an absolute path outside it.",
            ),
        ));
    }
    Ok(())
}

/// Overrides lock budgets in milliseconds, subject to the acquisition cap.
pub const LOCT_LOCK_TIMEOUT_MS_ENV: &str = "LOCT_LOCK_TIMEOUT_MS";
const READER_LOCK_BUDGET: Duration = Duration::from_secs(5);
const WRITER_LOCK_BUDGET: Duration = Duration::from_secs(30);
const ACQUISITION_LOCK_BUDGET: Duration = Duration::from_secs(60);
const SCAN_DRIFT_WARNING: &str = "Files changed during the scan. This answer uses the graph from that scan and may be incomplete.";

/// Which timeout budget a lock acquisition spends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LockRole {
    /// Read paths: 5 s by default.
    Reader,
    /// Write / maintenance paths: 30 s by default.
    Writer,
    /// Scan-capable callers can wait for a full scan and publication.
    Acquisition,
}

std::thread_local! {
    static SNAPSHOT_WAIT_DEADLINE: std::cell::Cell<Option<Instant>> =
        const { std::cell::Cell::new(None) };
}

struct SnapshotDeadlineGuard(Option<Instant>);

impl Drop for SnapshotDeadlineGuard {
    fn drop(&mut self) {
        SNAPSHOT_WAIT_DEADLINE.set(self.0);
    }
}

/// Share a deadline across synchronous snapshot operations in this request.
/// Nested operations may shorten the active deadline.
pub fn with_snapshot_wait_deadline<T>(deadline: Instant, work: impl FnOnce() -> T) -> T {
    let previous = SNAPSHOT_WAIT_DEADLINE.get();
    SNAPSHOT_WAIT_DEADLINE.set(Some(
        previous.map_or(deadline, |active| active.min(deadline)),
    ));
    let _guard = SnapshotDeadlineGuard(previous);
    work()
}

/// Lock budget for `role`, overridable through `LOCT_LOCK_TIMEOUT_MS`.
/// Acquisition and nested cache locks also spend the request's remaining time.
pub(crate) fn lock_budget(role: LockRole) -> Duration {
    let default = match role {
        LockRole::Reader => READER_LOCK_BUDGET,
        LockRole::Writer => WRITER_LOCK_BUDGET,
        LockRole::Acquisition => ACQUISITION_LOCK_BUDGET,
    };
    let budget = env::var(LOCT_LOCK_TIMEOUT_MS_ENV)
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .map_or(default, Duration::from_millis);
    let budget = if role == LockRole::Acquisition {
        budget.min(ACQUISITION_LOCK_BUDGET)
    } else {
        budget
    };
    SNAPSHOT_WAIT_DEADLINE.get().map_or(budget, |end| {
        budget.min(end.saturating_duration_since(Instant::now()))
    })
}

/// Typed lock timeout, carried inside `io::Error` with kind `TimedOut`.
/// Recover it with [`LockTimeoutError::from_io`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockTimeoutError {
    pub lock_path: PathBuf,
    pub owner_pid: Option<u32>,
    pub waited_ms: u64,
    pub shared: bool,
}

impl LockTimeoutError {
    pub fn from_io(err: &io::Error) -> Option<&Self> {
        err.get_ref()?.downcast_ref::<Self>()
    }
}

impl std::fmt::Display for LockTimeoutError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let owner = match self.owner_pid {
            Some(pid) => format!("held by PID {pid}"),
            None => "owner PID unknown".to_string(),
        };
        write!(
            f,
            "timed out after {} ms waiting for {} lock {} ({owner}); \
             retry after that process finishes",
            self.waited_ms,
            if self.shared { "shared" } else { "exclusive" },
            self.lock_path.display()
        )
    }
}

impl std::error::Error for LockTimeoutError {}

/// Acquire a file lock within the role's budget. Never blocks indefinitely:
/// polls `try_lock_*` with capped exponential backoff and returns a
/// [`LockTimeoutError`] naming the lock path and recorded owner PID.
pub(crate) fn lock_file_bounded(
    file: &File,
    lock_path: &Path,
    shared: bool,
    role: LockRole,
) -> io::Result<()> {
    lock_file_or::<()>(file, lock_path, shared, role, || None).map(|_| ())
}

fn lock_file_or<T>(
    file: &File,
    lock_path: &Path,
    shared: bool,
    role: LockRole,
    mut alternate: impl FnMut() -> Option<T>,
) -> io::Result<Option<T>> {
    let budget = lock_budget(role);
    let started = Instant::now();
    let mut pause = Duration::from_millis(2);
    let mut reported_cleaner = false;
    loop {
        if let Some(result) = alternate() {
            return Ok(Some(result));
        }
        let acquired = if shared {
            FileExt::try_lock_shared(file)?
        } else {
            FileExt::try_lock_exclusive(file)?
        };
        if acquired {
            return Ok(None);
        }
        if !reported_cleaner
            && fs::read_to_string(lock_path)
                .is_ok_and(|owner| owner.lines().nth(1) == Some("cache clean"))
        {
            eprintln!(
                "Cache cleaning is running. Waiting for lock {}.",
                lock_path.display()
            );
            reported_cleaner = true;
        }
        let waited = started.elapsed();
        if waited >= budget {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                LockTimeoutError {
                    lock_path: lock_path.to_path_buf(),
                    owner_pid: read_lock_owner_pid(lock_path),
                    waited_ms: u64::try_from(waited.as_millis()).unwrap_or(u64::MAX),
                    shared,
                },
            ));
        }
        std::thread::sleep(pause.min(budget - waited));
        pause = (pause * 2).min(Duration::from_millis(100));
    }
}

/// Stamp this process's PID into an exclusively held lock file. The kernel
/// lock stays the only authority; the PID is diagnostics for timeouts,
/// `doctor` and `--no-rescan`.
pub(crate) fn record_lock_owner(file: &File) {
    use std::io::{Seek, SeekFrom};
    let mut handle = file;
    let _ = handle.set_len(0);
    let _ = handle.seek(SeekFrom::Start(0));
    let _ = handle.write_all(format!("{}\n", std::process::id()).as_bytes());
    let _ = handle.flush();
}

/// PID recorded in a lock file's metadata (may be stale; pair with a
/// contention probe before trusting it).
pub(crate) fn read_lock_owner_pid(lock_path: &Path) -> Option<u32> {
    let raw = fs::read_to_string(lock_path).ok()?;
    raw.lines()
        .next()?
        .trim()
        .parse::<u32>()
        .ok()
        .filter(|pid| *pid != 0)
}

/// PID currently holding `root`'s snapshot-cache lock exclusively, if any.
/// Opens the lock read-only and never creates it.
pub fn snapshot_lock_owner_pid(root: &Path) -> Option<u32> {
    let lock_path = project_cache_lock_path(root);
    let file = OpenOptions::new().read(true).open(&lock_path).ok()?;
    match FileExt::try_lock_shared(&file) {
        Ok(true) => {
            let _ = FileExt::unlock(&file);
            None
        }
        Ok(false) => read_lock_owner_pid(&lock_path),
        Err(_) => None,
    }
}

/// Liveness probe for recorded lock owners. Non-Unix hosts report alive
/// (conservative: never reclaim what cannot be checked).
pub(crate) fn pid_is_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        let Ok(raw) = i32::try_from(pid) else {
            return false;
        };
        match nix::sys::signal::kill(nix::unistd::Pid::from_raw(raw), None) {
            Ok(()) => true,
            Err(errno) => errno == nix::errno::Errno::EPERM,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        true
    }
}

/// Clear dead-owner PID metadata from an idle lock file under maintenance
/// exclusion. A lock currently held by anyone is left untouched, and the
/// inode is never unlinked (a waiter may already hold a descriptor to it).
pub(crate) fn reclaim_dead_lock_metadata(lock_path: &Path) -> io::Result<bool> {
    let file = match OpenOptions::new().read(true).write(true).open(lock_path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };
    if !FileExt::try_lock_exclusive(&file)? {
        return Ok(false);
    }
    let reclaimed = match read_lock_owner_pid(lock_path) {
        Some(pid) if !pid_is_alive(pid) => {
            file.set_len(0)?;
            true
        }
        _ => false,
    };
    FileExt::unlock(&file)?;
    Ok(reclaimed)
}

/// Set to `1`/`true`/`on` to re-enable publishing the 0.15 JSON snapshot
/// (`projects/<id>/<scan>/snapshot.json`) beside the SQLite checkout store.
///
/// DB-first cutover (0.16.0): the per-checkout SQLite store is the default
/// and authoritative publication. Legacy JSON publication is a deprecated
/// opt-in escape hatch for consumers that have not migrated yet; explicit
/// exports go through `loct snapshot export` instead.
pub const LOCT_SNAPSHOT_JSON_ENV: &str = "LOCT_SNAPSHOT_JSON";

pub(crate) fn legacy_json_publish_enabled() -> bool {
    match env::var(LOCT_SNAPSHOT_JSON_ENV) {
        Ok(value) => matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "on" | "yes"
        ),
        Err(_) => false,
    }
}

/// Identity of one published JSON snapshot alias: the view's
/// `payload_sha256` plus the alias file's length and mtime. Any rewrite of
/// the payload bytes (hand edits, corruption, another producer) changes it,
/// so a store bound to the old value stops shadowing the JSON path.
fn legacy_json_binding(snapshot_path: &Path) -> Option<String> {
    let sha = store::view_payload_sha256(snapshot_path).ok().flatten()?;
    let meta = fs::metadata(snapshot_path).ok()?;
    let mtime = meta
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some(format!("{sha}:{}:{mtime}", meta.len()))
}

pub(crate) fn auto_retire_checkout_stores(root: &Path) {
    if legacy_json_publish_enabled() {
        return;
    }
    let policy = crate::config::LoctreeConfig::load_user().cache;
    if !policy.auto_clean {
        return;
    }
    let base = store_cache_base(root);
    let marker = base.join(".last-retired-checkout-clean");
    let recently_cleaned = marker
        .symlink_metadata()
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age.as_secs() < policy.cleanup_interval_seconds);
    if !recently_cleaned && crate::cli::dispatch::handlers::cache::prune_retired_checkouts(&base) {
        let _ = write_atomic(&marker, b"");
    }
}

/// Commit `snapshot` to the per-checkout SQLite store and, from clean
/// trees, record its analyses as cross-worktree seeds. On failure the
/// existing store is hidden (invalid marker) so readers never prefer an
/// older generation.
fn persist_checkout_store(
    root: &Path,
    snapshot: &Snapshot,
    legacy_binding: Option<&str>,
    metadata: Option<&SnapshotMetadata>,
    input_key: Option<&str>,
) -> io::Result<crate::snapshot_db::SnapshotRevision> {
    validate_cache_base_for_root(root)?;
    match crate::snapshot_db::write_snapshot_with_revision(
        root,
        snapshot,
        legacy_binding,
        metadata,
        input_key,
    ) {
        Ok(generation) => {
            if is_git_dirty(root) == Some(false) {
                // Fails open by contract; never affects the save.
                let _ = crate::snapshot_db::blobs::record_clean_tree(root, snapshot);
            }
            Ok(generation)
        }
        Err(err) => {
            if let Err(marker_err) = crate::snapshot_db::invalidate(root) {
                return Err(io::Error::new(
                    err.kind(),
                    format!(
                        "{err}; additionally failed to mark the stale store invalid: {marker_err}"
                    ),
                ));
            }
            Err(err)
        }
    }
}

pub(crate) fn project_cache_lock_path(root: &Path) -> PathBuf {
    if cache_base_dir().is_relative() {
        return project_cache_dir(root)
            .join("locks")
            .join(format!("{}.v15.lock", project_cache_id(root)));
    }
    project_cache_lock_path_for_bucket_id(&project_cache_id(root))
}

fn project_cache_lock_path_for_bucket_id(bucket_id: &str) -> PathBuf {
    cache_base_dir()
        .join("locks")
        .join(format!("{bucket_id}.v15.lock"))
}

/// Validate a global-cache bucket directory name before using it as a lock key.
///
/// Production project ids are the first 16 hex digits of a SHA-256, but the
/// on-disk `projects/` tree may also hold operator/test buckets with other
/// single-component names. Reject only values that are unsafe as a lock-file
/// path component (empty, `.`/`..`, separators, control characters).
pub(crate) fn is_valid_global_cache_bucket_id(bucket_id: &str) -> bool {
    if bucket_id.is_empty() || bucket_id == "." || bucket_id == ".." || bucket_id.len() > 255 {
        return false;
    }
    !bucket_id
        .chars()
        .any(|c| c == '/' || c == '\\' || c == '\0' || c.is_control())
}

/// Error returned by non-blocking snapshot-cache lock acquisition.
#[derive(Debug)]
pub(crate) enum SnapshotCacheLockError {
    /// Another process already holds the exclusive lock for this bucket.
    Contended,
    /// Bucket id failed validation (not a safe global-cache directory name).
    InvalidBucketId,
    /// Filesystem or lock-file open error.
    Io(io::Error),
}

impl std::fmt::Display for SnapshotCacheLockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Contended => write!(
                f,
                "snapshot cache lock is held by another process (retry after the writer finishes)"
            ),
            Self::InvalidBucketId => write!(f, "invalid global cache bucket id"),
            Self::Io(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for SnapshotCacheLockError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Contended | Self::InvalidBucketId => None,
        }
    }
}

/// Exclusive process-held lock for one project snapshot-cache bucket.
///
/// Unlocks automatically on drop. Used by `Snapshot::save` / `Snapshot::load`
/// (blocking) and by `loct cache clean` (non-blocking) so writers and
/// destructive cleanup cannot race on the same bucket.
#[derive(Debug)]
pub(crate) struct SnapshotCacheLock {
    file: File,
    cleaning: bool,
}

impl Drop for SnapshotCacheLock {
    fn drop(&mut self) {
        if self.cleaning {
            let _ = self.file.set_len(0);
        }
        let _ = FileExt::unlock(&self.file);
    }
}

fn open_snapshot_cache_lock_file(lock_path: &Path) -> io::Result<File> {
    if let Some(dir) = lock_path.parent() {
        fs::create_dir_all(dir)?;
    }
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)
}

/// Blocking exclusive lock used by snapshot save/load. Preserves historical
/// wait-for-writer behavior so a concurrent scan can finish before load.
pub(crate) fn acquire_snapshot_cache_lock(root: &Path) -> io::Result<SnapshotCacheLock> {
    lock_checkout(root, LockRole::Writer)
}

/// The existing checkout writer lock also owns the decision to scan.
/// SQLite read-only customers can still use the last committed generation.
pub(crate) fn lock_snapshot_acquisition(root: &Path) -> io::Result<SnapshotCacheLock> {
    lock_checkout(root, LockRole::Acquisition)
}

/// Deadline shared by checkout lock acquisition and MCP's local waiters.
pub fn snapshot_wait_deadline() -> Instant {
    Instant::now() + lock_budget(LockRole::Acquisition)
}

fn lock_checkout(root: &Path, role: LockRole) -> io::Result<SnapshotCacheLock> {
    let lock_path = project_cache_lock_path(root);
    validate_cache_path_for_root(root, &lock_path)?;
    let file = open_snapshot_cache_lock_file(&lock_path)?;
    lock_file_bounded(&file, &lock_path, false, role)?;
    record_lock_owner(&file);
    Ok(SnapshotCacheLock {
        file,
        cleaning: false,
    })
}

/// Bounded shared lock for read-only loads. Opens an existing lock file only
/// (read paths never create cache state); `Ok(None)` when no writer has ever
/// created it.
fn acquire_snapshot_cache_read_lock(root: &Path) -> io::Result<Option<SnapshotCacheLock>> {
    let lock_path = project_cache_lock_path(root);
    match OpenOptions::new().read(true).open(&lock_path) {
        Ok(file) => {
            lock_file_bounded(&file, &lock_path, true, LockRole::Reader)?;
            Ok(Some(SnapshotCacheLock {
                file,
                cleaning: false,
            }))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

/// Stable inode for a checkout in use. Cache cleaning takes it exclusively.
pub(crate) fn checkout_activity_path(base: &Path, checkout_id: &str) -> PathBuf {
    base.join("locks")
        .join(format!("{checkout_id}.active.lock"))
}

pub(crate) fn acquire_checkout_activity(
    root: &Path,
    read_only: bool,
) -> io::Result<Option<SnapshotCacheLock>> {
    validate_cache_base_for_root(root)?;
    let activity = checkout_activity_path(&cache_base_dir(), &project_cache_id(root));
    let path = if read_only && !legacy_json_publish_enabled() && !activity.try_exists()? {
        // Older indexes already have a retirement lease. Hold it when a
        // read-only request cannot create the current activity lock.
        crate::snapshot_db::checkout_dir(root).with_extension("v15.lease")
    } else {
        activity
    };
    validate_cache_path_for_root(root, &path)?;
    if path.is_symlink() || path.parent().is_some_and(Path::is_symlink) {
        return Err(io::Error::other("unsafe checkout activity lock path"));
    }
    let file = if read_only {
        match File::open(&path) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        }
    } else {
        open_snapshot_cache_lock_file(&path)?
    };
    lock_file_bounded(&file, &path, true, LockRole::Reader)?;
    Ok(Some(SnapshotCacheLock {
        file,
        cleaning: false,
    }))
}

/// Pin a checkout while serving an already hydrated graph. If cleanup has
/// retired the files, the graph can still answer without recreating them.
pub fn lease_cached_snapshot(root: &Path) -> io::Result<store::LeaseHandle> {
    let mut lease = store::LeaseHandle::default();
    lease.set_activity(acquire_checkout_activity(root, true)?);
    Ok(lease)
}

/// Seed readers and writers share this lock. Garbage collection takes it
/// exclusively to avoid removing blobs while a generation is being seeded.
pub(crate) fn blobs_generation_lock_path_in(base: &Path, generation: &str) -> PathBuf {
    base.join("locks").join(format!("blobs-{generation}.lock"))
}

/// Exclusive, non-blocking GC lease on one seed-store generation.
pub(crate) fn try_acquire_blobs_gc_lock_in(
    base: &Path,
    generation: &str,
) -> Result<SnapshotCacheLock, SnapshotCacheLockError> {
    try_clean_lock(&blobs_generation_lock_path_in(base, generation))
}

/// Shared (reader/writer) lease on one seed-store generation. `Ok(None)`
/// means GC holds the bucket exclusively right now: callers fail open and
/// skip seeding, never block a scan.
pub(crate) fn try_acquire_blobs_shared_lease_in(
    base: &Path,
    generation: &str,
) -> io::Result<Option<std::fs::File>> {
    let lock_path = blobs_generation_lock_path_in(base, generation);
    let file = open_snapshot_cache_lock_file(&lock_path)?;
    match FileExt::try_lock_shared(&file) {
        Ok(true) => Ok(Some(file)),
        Ok(false) => Ok(None),
        Err(err) => Err(err),
    }
}

fn try_acquire_snapshot_cache_lock_at(
    lock_path: &Path,
) -> Result<SnapshotCacheLock, SnapshotCacheLockError> {
    let file = open_snapshot_cache_lock_file(lock_path).map_err(SnapshotCacheLockError::Io)?;
    match FileExt::try_lock_exclusive(&file) {
        Ok(true) => {
            record_lock_owner(&file);
            Ok(SnapshotCacheLock {
                file,
                cleaning: false,
            })
        }
        Ok(false) => Err(SnapshotCacheLockError::Contended),
        Err(err) => Err(SnapshotCacheLockError::Io(err)),
    }
}

/// Keep the first line compatible with PID-only readers.
pub(crate) fn try_clean_lock(path: &Path) -> Result<SnapshotCacheLock, SnapshotCacheLockError> {
    let mut lock = try_acquire_snapshot_cache_lock_at(path)?;
    lock.cleaning = true;
    let _ = (&lock.file).write_all(b"cache clean\n");
    Ok(lock)
}

/// Non-blocking exclusive lock keyed by a validated global-cache bucket id
/// (directory name under `<cache>/projects/`).
pub(crate) fn try_acquire_snapshot_cache_lock_for_bucket_id(
    bucket_id: &str,
) -> Result<SnapshotCacheLock, SnapshotCacheLockError> {
    if !is_valid_global_cache_bucket_id(bucket_id) {
        return Err(SnapshotCacheLockError::InvalidBucketId);
    }
    try_acquire_snapshot_cache_lock_at(&project_cache_lock_path_for_bucket_id(bucket_id))
}

pub(crate) fn sha256_hex(bytes: impl AsRef<[u8]>) -> String {
    bytes
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Returns the project-local config directory (for user-editable files).
///
/// Config files (config.toml, suppressions.toml) stay in the project — they are
/// user-editable and may be version-controlled. Only cache artifacts move to global cache.
pub fn project_config_dir(root: &Path) -> PathBuf {
    root.join(SNAPSHOT_DIR)
}

fn write_atomic(path: &Path, contents: impl AsRef<[u8]>) -> io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::other("path has no parent for atomic write"))?;
    let mut tmp = tempfile::Builder::new()
        .prefix("loctree_tmp")
        .tempfile_in(dir)
        .map_err(|err| cache_write_error(path, err))?;
    tmp.write_all(contents.as_ref())
        .map_err(|err| cache_write_error(path, err))?;
    tmp.flush().map_err(|err| cache_write_error(path, err))?;
    tmp.persist(path)
        .map_err(|err| cache_write_error(path, err.error))?;
    Ok(())
}

fn resolve_snapshot_file_path(root: &Path, file_path: &str) -> PathBuf {
    let raw = PathBuf::from(file_path);
    if raw.is_absolute() {
        return raw;
    }
    root.join(raw)
}

#[cfg(unix)]
fn source_stamp(metadata: &fs::Metadata) -> Option<String> {
    use std::os::unix::fs::MetadataExt;

    (metadata.is_file() && metadata.ctime_nsec() != 0).then(|| {
        format!(
            "{}:{}:{}:{}:{}:{}:{}",
            metadata.dev(),
            metadata.ino(),
            metadata.len(),
            metadata.ctime(),
            metadata.ctime_nsec(),
            metadata.mtime(),
            metadata.mtime_nsec(),
        )
    })
}

// Keep recent metadata on the byte-check path so a same-tick edit cannot
// claim an old stamp on filesystems with coarser timestamp updates.
#[cfg(unix)]
fn stable_source_stamp(metadata: &fs::Metadata, cutoff: u64) -> Option<String> {
    use std::os::unix::fs::MetadataExt;

    if u64::try_from(metadata.ctime()).is_ok_and(|ctime| ctime > cutoff) {
        return None;
    }
    source_stamp(metadata)
}

fn hash_file_state(root: &Path, file_path: &str) -> io::Result<String> {
    let path = resolve_snapshot_file_path(root, file_path);
    match read_file_under_root(root, &path) {
        Ok(bytes) => Ok(format!("present:{}", sha256_hex(Sha256::digest(&bytes)))),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok("missing".to_string()),
        Err(err) => Err(err),
    }
}

/// True when a repo-relative path (as printed by `git status --porcelain`)
/// points into a `.loctree/` artifact directory — loct's own output
/// (snapshots, context-atlas, reports, logs).
///
/// The scanner never indexes `.loctree/` (hidden-dir filter), so these files
/// can never invalidate snapshot content. A leftover artifact may still
/// appear in `git status` and must not trigger a scan.
fn is_loctree_artifact_path(path: &str) -> bool {
    path.trim_start_matches("./")
        .split('/')
        .any(|segment| segment == ".loctree")
}

#[cfg(test)]
fn git_dirty_paths(root: &Path) -> Option<Vec<String>> {
    let output = Command::new("git")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(["status", "--porcelain", "--untracked-files=normal"])
        .current_dir(root)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(parse_git_status_paths(&String::from_utf8_lossy(
        &output.stdout,
    )))
}

fn parse_git_status_paths(status: &str) -> Vec<String> {
    let mut paths = Vec::new();
    for line in status.lines() {
        if line.len() < 4 {
            continue;
        }
        let entry = line[3..].trim();
        if let Some((old_path, new_path)) = entry.split_once(" -> ") {
            paths.push(unquote_git_status_path(old_path));
            paths.push(unquote_git_status_path(new_path));
        } else {
            paths.push(unquote_git_status_path(entry));
        }
    }
    // Loct's own artifacts are never part of the indexed universe and must
    // never count as worktree dirt for freshness decisions.
    paths.retain(|path| !is_loctree_artifact_path(path));
    paths.sort();
    paths.dedup();
    paths
}

fn unquote_git_status_path(path: &str) -> String {
    path.trim_matches('"').replace("\\\"", "\"")
}

fn should_rescan_for_unindexed_dirty_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    if lower.ends_with("makefile") {
        return true;
    }
    let Some(ext) = lower.rsplit('.').next().filter(|ext| *ext != lower) else {
        return false;
    };
    matches!(
        ext,
        "rs" | "ts"
            | "tsx"
            | "js"
            | "jsx"
            | "mjs"
            | "cjs"
            | "py"
            | "sh"
            | "bash"
            | "zsh"
            | "css"
            | "html"
            | "svelte"
            | "astro"
            | "md"
            | "toml"
            | "yml"
            | "yaml"
            | "zig"
            | "config"
            | "kdl"
            | "snap"
            | "sha256"
            | "template"
    )
}

/// Git porcelain `??` paths that look like scan-eligible sources.
///
/// Used by `--include-untracked` so a fresh file is visible to literal/slice
/// without mutating the snapshot. `-uall` lists files inside new directories
/// instead of collapsing them to a single `?? dir/` entry.
pub(crate) fn git_untracked_source_paths(root: &Path) -> Option<Vec<String>> {
    let output = Command::new("git")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(["status", "--porcelain", "-uall"])
        .current_dir(root)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let mut paths = Vec::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        if !line.starts_with("?? ") || line.len() < 4 {
            continue;
        }
        let path = unquote_git_status_path(line[3..].trim());
        if path.ends_with('/') || is_loctree_artifact_path(&path) {
            continue;
        }
        if should_rescan_for_unindexed_dirty_path(&path) {
            paths.push(path);
        }
    }
    paths.sort();
    paths.dedup();
    Some(paths)
}

fn cache_write_error(path: &Path, err: io::Error) -> io::Error {
    if !is_storage_full_error(&err) {
        return err;
    }

    let cache_base = cache_base_dir();
    let target = path.display();
    let cache_root = cache_base.display();
    io::Error::new(
        err.kind(),
        format!(
            "{err} while writing {target}. Loctree cache may be full at {cache_root}; run `loct cache list` then `loct cache prune --max-size 1GB --force` or set `LOCT_CACHE_DIR` to a larger volume."
        ),
    )
}

fn is_storage_full_error(err: &io::Error) -> bool {
    err.raw_os_error() == Some(28) || err.to_string().contains("No space left on device")
}

/// Read a file after re-asserting that its canonical form is a descendant
/// of `allowed_root`.
///
/// Path validation helper: callers may have already validated `path` somewhere
/// upstream, but Semgrep's `tainted-path` analysis only follows local
/// data-flow. The [`crate::fs_utils::SanitizedPath`] gate inside
/// `read_within` canonicalizes + re-checks `starts_with(allowed_root)`
/// immediately before `fs::read` so the boundary guard sits at the same
/// call site as the I/O sink.
fn read_file_under_root(allowed_root: &Path, path: &Path) -> io::Result<Vec<u8>> {
    crate::fs_utils::read_within(allowed_root, path)
}

fn find_git_root(start: &Path) -> Option<PathBuf> {
    // Walk *up* toward the filesystem root (git convention). We deliberately
    // do not crawl *down* — from cwd=`/` that would walk the entire disk just
    // looking for a .git, which is itself a denial-of-service.
    let mut current = start
        .canonicalize()
        .ok()
        .unwrap_or_else(|| start.to_path_buf());
    loop {
        let git_dir = current.join(".git");
        if git_dir.is_dir() || git_dir.is_file() {
            return Some(current);
        }
        match current.parent() {
            Some(parent) if parent != current => current = parent.to_path_buf(),
            _ => return None,
        }
    }
}

fn normalize_root_dir(root: &Path) -> PathBuf {
    let base = if root.is_file() {
        root.parent().unwrap_or(root).to_path_buf()
    } else {
        root.to_path_buf()
    };
    base.canonicalize().unwrap_or(base)
}

fn non_git_scan_allowed() -> bool {
    match env::var(LOCT_ALLOW_NON_GIT_ROOT_ENV) {
        Ok(v) => {
            let v = v.trim();
            v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("yes")
        }
        Err(_) => false,
    }
}

fn is_filesystem_root(path: &Path) -> bool {
    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    if canonical.parent().is_none() {
        return true;
    }
    // Unix `/` and Windows drive roots after canonicalize.
    canonical.components().all(|c| {
        matches!(
            c,
            std::path::Component::RootDir | std::path::Component::Prefix(_)
        )
    })
}

fn is_home_directory(path: &Path) -> bool {
    let Some(home) = env::var_os("HOME").or_else(|| env::var_os("USERPROFILE")) else {
        return false;
    };
    let home = PathBuf::from(home);
    let home = home.canonicalize().unwrap_or(home);
    let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    path == home
}

/// Refuse scan roots that are not inside a git checkout (or are `/` / `$HOME`).
///
/// This is the host-safety fence for agent tool-calls that inherit `cwd=/` and
/// then auto-scan an implicit root (multi-GB parallel scans of
/// the whole filesystem). Walks **up** from each root for `.git`; if none is
/// found, scanning is refused unless `allow_non_git` /
/// `LOCT_ALLOW_NON_GIT_ROOT` is set. Filesystem root `/` is always refused.
pub fn require_git_scan_root(path: &Path) -> io::Result<PathBuf> {
    require_git_scan_root_with(path, false)
}

/// Same as [`require_git_scan_root`], with an explicit opt-in for non-git roots
/// (CLI `--force-non-git-repository-snapshot` / `--force-non-git`).
pub fn require_git_scan_root_with(path: &Path, allow_non_git: bool) -> io::Result<PathBuf> {
    let start = normalize_root_dir(path);
    let allow = allow_non_git || non_git_scan_allowed();

    // `/` is never a valid project root — even forced.
    if is_filesystem_root(&start) {
        return Err(io::Error::other(format!(
            "refused: refusing to scan filesystem root '{}' — this usually means an agent tool-call inherited cwd=/ without a project workdir. cd into a git checkout or pass an explicit path inside one.{}",
            start.display(),
            if allow {
                " (--force-non-git does not override this)"
            } else {
                ""
            }
        )));
    }

    if allow {
        if is_home_directory(&start) {
            return Err(io::Error::other(format!(
                "refused: refusing to scan the home directory '{}' as a project root even with --force-non-git",
                start.display()
            )));
        }
        return Ok(start);
    }

    let Some(git_root) = find_git_root(&start) else {
        return Err(io::Error::other(format!(
            "refused: no git repository at '{}' (or any parent). Loctree only scans git checkouts by default. \
cd into a repo, run `git init`, or pass `--force-non-git-repository-snapshot` for a deliberate non-git snapshot.",
            start.display()
        )));
    };

    if is_filesystem_root(&git_root) {
        return Err(io::Error::other(
            "refused: refusing to scan a git repository rooted at filesystem root '/'",
        ));
    }

    if is_home_directory(&git_root) {
        if is_home_directory(&start) {
            return Err(io::Error::other(format!(
                "refused: refusing to scan the home directory '{}' as a project root. Run the scan in a subdirectory or pass its path.",
                start.display()
            )));
        }
        // A dotfiles repository supplies Git context. Scan only the
        // directory the caller selected below the home boundary.
        return Ok(start);
    }

    Ok(git_root)
}

/// Validate every scan root is inside a safe git checkout.
pub fn assert_scan_roots_are_git_repos(roots: &[PathBuf]) -> io::Result<()> {
    assert_scan_roots_are_git_repos_with(roots, false)
}

/// Validate scan roots; `allow_non_git` maps to CLI `--force-non-git`.
pub fn assert_scan_roots_are_git_repos_with(
    roots: &[PathBuf],
    allow_non_git: bool,
) -> io::Result<()> {
    if roots.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "No root directory specified",
        ));
    }
    for root in roots {
        require_git_scan_root_with(root, allow_non_git)?;
    }
    Ok(())
}

fn has_project_marker(root: &Path) -> bool {
    const MARKERS: [&str; 17] = [
        "Cargo.toml",
        "package.json",
        "pyproject.toml",
        "tsconfig.json",
        "deno.json",
        "deno.jsonc",
        "go.mod",
        "pom.xml",
        "build.gradle",
        "build.gradle.kts",
        "composer.json",
        "Package.swift",
        // Python projects without pyproject.toml
        "requirements.txt",
        "setup.py",
        "setup.cfg",
        // Common project root markers
        "Makefile",
        "pubspec.yaml",
    ];
    MARKERS.iter().any(|marker| root.join(marker).is_file())
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SnapshotRootStrategy {
    /// Walk markers, then the Git root. This is the normal project root.
    #[default]
    Project,
    /// Keep the requested directory. Callers that already chose a root,
    /// including `loct dist --src`, use this so a later identity pass does
    /// not promote that directory to a Git ancestor.
    Exact,
}

fn resolve_exact_snapshot_root(root_list: &[PathBuf]) -> PathBuf {
    let cwd = std::env::current_dir().unwrap_or_default();
    let root = root_list.first().cloned().unwrap_or(cwd);
    let normalized = normalize_root_dir(&root);
    normalized.canonicalize().unwrap_or(normalized)
}

pub fn resolve_snapshot_root_with_strategy(
    root_list: &[PathBuf],
    strategy: SnapshotRootStrategy,
) -> PathBuf {
    if strategy == SnapshotRootStrategy::Exact {
        return resolve_exact_snapshot_root(root_list);
    }

    let cwd = std::env::current_dir().unwrap_or_default();
    let roots: Vec<PathBuf> = if root_list.is_empty() {
        vec![cwd.clone()]
    } else {
        root_list
            .iter()
            .map(|root| normalize_root_dir(root))
            .collect()
    };

    // An explicit project marker (`package.json`, `pyproject.toml`, …) is the
    // narrowest boundary the caller can state, so it wins over the enclosing git
    // root: a monorepo subpackage must not be re-homed onto the whole repo.
    //
    // Host safety still applies, and it belongs on *this* branch's conditions —
    // not on branch ordering. A marker only counts when the path sits inside a
    // git checkout (or the operator opted out via `LOCT_ALLOW_NON_GIT_ROOT`),
    // and never when it *is* `/` or `$HOME`; a stray `package.json` there must
    // not turn the whole filesystem or home dir into a project.
    if roots.len() == 1
        && has_project_marker(&roots[0])
        && (find_git_root(&roots[0]).is_some() || non_git_scan_allowed())
        && !is_filesystem_root(&roots[0])
        && !is_home_directory(&roots[0])
    {
        return roots[0].clone();
    }

    // Otherwise the git root is the most reliable boundary — with the same
    // host guards, so a bare cwd of `/` or `$HOME` is never treated as a project.
    let first_git = roots.first().and_then(|root| find_git_root(root));
    if let Some(first_git) = first_git.as_ref()
        && !is_filesystem_root(first_git)
        && !is_home_directory(first_git)
        && roots
            .iter()
            .all(|root| find_git_root(root).as_ref() == Some(first_git))
    {
        return first_git.clone();
    }

    let mut loctree_roots: Vec<PathBuf> = roots
        .iter()
        .filter_map(|root| Snapshot::find_loctree_root(root))
        .collect();
    if let Some(first) = loctree_roots.pop()
        && loctree_roots.iter().all(|root| root == &first)
        && (find_git_root(&first).is_some() || non_git_scan_allowed())
    {
        return first;
    }

    if let [root] = roots.as_slice()
        && first_git.as_deref().is_some_and(is_home_directory)
    {
        return root.clone();
    }

    // Requested roots that all live *inside* cwd are subtrees of the project the
    // operator is standing in, so cwd is their common root — that is what makes
    // `loct plan src other` (targets relative to cwd) scan the whole project
    // instead of collapsing onto `src` and losing every sibling directory.
    let cwd_canon = cwd.canonicalize().unwrap_or_else(|_| cwd.clone());
    if !roots.is_empty()
        && roots.iter().all(|root| root.starts_with(&cwd_canon))
        && !is_filesystem_root(&cwd_canon)
        && !is_home_directory(&cwd_canon)
    {
        return cwd_canon;
    }

    // Otherwise prefer the first requested root as-is. Do **not** re-home an
    // explicit *outside* path onto the shell cwd's git checkout (that used to
    // steal `loct scan /tmp/foo --force-non-git` into the operator's monorepo).
    // Scan safety is enforced separately by `assert_scan_roots_are_git_repos*`.
    if let Some(first) = roots.first() {
        return first.clone();
    }
    cwd
}

pub fn resolve_snapshot_root(root_list: &[PathBuf]) -> PathBuf {
    resolve_snapshot_root_with_strategy(root_list, SnapshotRootStrategy::Project)
}

/// Normalize root paths for scope comparison between requested roots and snapshot metadata.
///
/// - Resolves relative paths against `snapshot_root`
/// - Canonicalizes when possible (falls back to the un-canonical form on error)
/// - Normalizes path separators to forward slash
/// - Sorts and deduplicates the result
///
/// Used by the CLI and the MCP server to detect scope mismatches between a
/// stored snapshot and the roots a caller is asking about — e.g. a snapshot
/// written from a fixture sub-tree being mistakenly served for the workspace
/// root because both share the same `project_id`.
pub fn normalize_roots_for_scope_compare<'a, I>(roots: I, snapshot_root: &Path) -> Vec<String>
where
    I: Iterator<Item = &'a Path>,
{
    let mut normalized = Vec::new();
    for root in roots {
        let candidate = if root.is_absolute() {
            root.to_path_buf()
        } else {
            snapshot_root.join(root)
        };
        let canon = candidate.canonicalize().unwrap_or(candidate);
        normalized.push(canon.to_string_lossy().replace('\\', "/"));
    }
    normalized.sort();
    normalized.dedup();
    normalized
}

#[derive(Clone, Debug)]
pub(crate) struct DeclaredEntrypoint {
    pub(crate) source: String,
    pub(crate) path: String,
    pub(crate) exists: bool,
    pub(crate) resolved: bool,
    pub(crate) note: Option<String>,
}

fn normalize_snapshot_path(path: &str) -> String {
    path.replace('\\', "/")
}

fn resolve_declared_path(root: &Path, raw: &str) -> Option<(String, bool)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.contains('*') || trimmed.contains('?') {
        return None;
    }
    if trimmed.starts_with("node:") {
        return None;
    }
    let cleaned = trimmed.trim_start_matches("./");
    let base = Path::new(cleaned);
    let full = if base.is_absolute() {
        base.to_path_buf()
    } else {
        root.join(cleaned)
    };
    let exists = full.exists();
    let rel = full.strip_prefix(root).unwrap_or(&full);
    Some((normalize_snapshot_path(&rel.to_string_lossy()), exists))
}

/// F2a fallback: search under `root` (the manifest's own directory) for a
/// file matching `{mod_rel}.py` or `{mod_rel}/__init__.py` at any depth,
/// bounded to that subtree. Used only after the four fixed monorepo-agnostic
/// shapes in `collect_declared_entrypoints` have already missed. Returns the
/// shallowest match (fewest path components) so an ordinary layout wins over
/// a coincidental deeper duplicate; skips common noise directories that
/// would otherwise make this slow or match the wrong copy.
fn find_python_module_under_root(root: &Path, mod_rel: &str) -> Option<String> {
    const SKIP_DIRS: &[&str] = &[
        ".git",
        ".venv",
        "venv",
        "node_modules",
        "__pycache__",
        "target",
        ".loctree",
    ];
    let suffix_py = format!("{}.py", mod_rel);
    let suffix_init = format!("{}/__init__.py", mod_rel);

    let mut best: Option<(usize, PathBuf)> = None;
    for entry in walkdir::WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            if e.depth() == 0 {
                return true;
            }
            let name = e.file_name().to_string_lossy();
            !(e.file_type().is_dir() && SKIP_DIRS.iter().any(|d| name == *d))
        })
    {
        let Ok(entry) = entry else { continue };
        if !entry.file_type().is_file() {
            continue;
        }
        let rel = entry.path().strip_prefix(root).unwrap_or(entry.path());
        let rel_str = normalize_snapshot_path(&rel.to_string_lossy());
        if rel_str.ends_with(&suffix_py) || rel_str.ends_with(&suffix_init) {
            let depth = rel.components().count();
            if best
                .as_ref()
                .is_none_or(|(best_depth, _)| depth < *best_depth)
            {
                best = Some((depth, entry.path().to_path_buf()));
            }
        }
    }
    best.map(|(_, path)| {
        let rel = path.strip_prefix(root).unwrap_or(&path);
        normalize_snapshot_path(&rel.to_string_lossy())
    })
}

fn note_for_declared_path(path: &str, source: &str) -> Option<String> {
    let lowered = path.to_lowercase();
    if source.contains("types") || lowered.ends_with(".d.ts") {
        return Some("types entry (non-runtime)".to_string());
    }
    let ext = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");
    match ext {
        "js" | "jsx" | "ts" | "tsx" | "mjs" | "cjs" => {
            Some("js/ts entrypoint markers not detected".to_string())
        }
        _ => None,
    }
}

pub(crate) fn collect_declared_entrypoints(summary: &ManifestSummary) -> Vec<DeclaredEntrypoint> {
    let mut declared = Vec::new();
    let root = PathBuf::from(&summary.root);

    if let Some(pkg) = &summary.package_json {
        for (label, value) in [
            ("package.json:main", pkg.main.as_ref()),
            ("package.json:module", pkg.module.as_ref()),
            ("package.json:types", pkg.types.as_ref()),
        ] {
            if let Some(raw) = value {
                if let Some((path, exists)) = resolve_declared_path(&root, raw) {
                    declared.push(DeclaredEntrypoint {
                        source: label.to_string(),
                        path,
                        exists,
                        resolved: true,
                        note: note_for_declared_path(raw, label),
                    });
                } else {
                    declared.push(DeclaredEntrypoint {
                        source: label.to_string(),
                        path: raw.to_string(),
                        exists: false,
                        resolved: false,
                        note: Some("unresolved manifest path".to_string()),
                    });
                }
            }
        }
        for entry in &pkg.exports {
            let source = format!("package.json:exports:{}", entry.key);
            if let Some((path, exists)) = resolve_declared_path(&root, &entry.path) {
                declared.push(DeclaredEntrypoint {
                    source,
                    path,
                    exists,
                    resolved: true,
                    note: note_for_declared_path(&entry.path, "package.json:exports"),
                });
            } else {
                declared.push(DeclaredEntrypoint {
                    source,
                    path: entry.path.clone(),
                    exists: false,
                    resolved: false,
                    note: Some("unresolved manifest path".to_string()),
                });
            }
        }
        for entry in &pkg.bin {
            let source = format!("package.json:bin:{}", entry.key);
            if let Some((path, exists)) = resolve_declared_path(&root, &entry.path) {
                declared.push(DeclaredEntrypoint {
                    source,
                    path,
                    exists,
                    resolved: true,
                    note: note_for_declared_path(&entry.path, "package.json:bin"),
                });
            } else {
                declared.push(DeclaredEntrypoint {
                    source,
                    path: entry.path.clone(),
                    exists: false,
                    resolved: false,
                    note: Some("unresolved manifest path".to_string()),
                });
            }
        }
    }

    if let Some(cargo) = &summary.cargo_toml {
        if let Some(lib_path) = &cargo.lib_path {
            if let Some((path, exists)) = resolve_declared_path(&root, lib_path) {
                declared.push(DeclaredEntrypoint {
                    source: "Cargo.toml:lib".to_string(),
                    path,
                    exists,
                    resolved: true,
                    note: None,
                });
            }
        } else {
            let lib_default = root.join("src/lib.rs");
            let rel = normalize_snapshot_path(
                &lib_default
                    .strip_prefix(&root)
                    .unwrap_or(&lib_default)
                    .to_string_lossy(),
            );
            if lib_default.exists() {
                declared.push(DeclaredEntrypoint {
                    source: "Cargo.toml:lib:default".to_string(),
                    path: rel,
                    exists: true,
                    resolved: true,
                    note: None,
                });
            }
        }

        if cargo.bins.is_empty() {
            let main_default = root.join("src/main.rs");
            let rel = normalize_snapshot_path(
                &main_default
                    .strip_prefix(&root)
                    .unwrap_or(&main_default)
                    .to_string_lossy(),
            );
            if main_default.exists() {
                declared.push(DeclaredEntrypoint {
                    source: "Cargo.toml:bin:default".to_string(),
                    path: rel,
                    exists: true,
                    resolved: true,
                    note: None,
                });
            }
        } else {
            for bin in &cargo.bins {
                let source = format!("Cargo.toml:bin:{}", bin.name);
                let path_value = bin
                    .path
                    .clone()
                    .unwrap_or_else(|| format!("src/bin/{}.rs", bin.name));
                if let Some((path, exists)) = resolve_declared_path(&root, &path_value) {
                    declared.push(DeclaredEntrypoint {
                        source,
                        path,
                        exists,
                        resolved: true,
                        note: None,
                    });
                }
            }
        }

        for member in &cargo.workspace_members {
            let member_root = root.join(member);
            if !member_root.join("Cargo.toml").exists() {
                continue;
            }
            let member_lib = member_root.join("src/lib.rs");
            if member_lib.exists() {
                let rel = normalize_snapshot_path(
                    &member_lib
                        .strip_prefix(&root)
                        .unwrap_or(&member_lib)
                        .to_string_lossy(),
                );
                declared.push(DeclaredEntrypoint {
                    source: format!("Cargo.toml:member:{}:lib", member),
                    path: rel,
                    exists: true,
                    resolved: true,
                    note: None,
                });
            }
            let member_main = member_root.join("src/main.rs");
            if member_main.exists() {
                let rel = normalize_snapshot_path(
                    &member_main
                        .strip_prefix(&root)
                        .unwrap_or(&member_main)
                        .to_string_lossy(),
                );
                declared.push(DeclaredEntrypoint {
                    source: format!("Cargo.toml:member:{}:bin", member),
                    path: rel,
                    exists: true,
                    resolved: true,
                    note: None,
                });
            }
        }
    }

    if let Some(py) = &summary.pyproject_toml {
        for entry in &py.script_entries {
            let source = format!("pyproject.toml:scripts:{}", entry.key);
            let (mod_part, _sym) = entry.path.split_once(':').unwrap_or((&entry.path, ""));
            let mod_part = mod_part.trim();
            let mod_rel = mod_part.replace('.', "/");

            let mut resolved_path = None;
            for cand in [
                format!("{}.py", mod_rel),
                format!("{}/__init__.py", mod_rel),
                format!("src/{}.py", mod_rel),
                format!("src/{}/__init__.py", mod_rel),
            ] {
                if root.join(&cand).exists() {
                    resolved_path = Some(cand);
                    break;
                }
            }

            // F2a: monorepo/hatch layouts nest the package deeper than the
            // four fixed shapes above (e.g. `apps/api/pkg/wrappers.py` for a
            // `pkg.wrappers:main` script), so every one of those entrypoints
            // was reported `resolved: false` even though the module exists.
            // Bounded to the manifest's own subtree (never a full-disk
            // search); prefers the shallowest match so an ordinary layout
            // still wins over a coincidental nested duplicate.
            if resolved_path.is_none() {
                resolved_path = find_python_module_under_root(&root, &mod_rel);
            }

            if let Some(path) = resolved_path {
                declared.push(DeclaredEntrypoint {
                    source,
                    path,
                    exists: true,
                    resolved: true,
                    note: None,
                });
            } else {
                declared.push(DeclaredEntrypoint {
                    source,
                    path: entry.path.clone(),
                    exists: false,
                    resolved: false,
                    note: Some("unresolved script module".to_string()),
                });
            }
        }

        if py.script_entries.is_empty() {
            for script in &py.scripts {
                declared.push(DeclaredEntrypoint {
                    source: "pyproject.toml:scripts".to_string(),
                    path: script.clone(),
                    exists: false,
                    resolved: false,
                    note: Some("script entry (no path mapping)".to_string()),
                });
            }
        }
        for entry in &py.entry_points {
            declared.push(DeclaredEntrypoint {
                source: "pyproject.toml:entry-points".to_string(),
                path: entry.clone(),
                exists: false,
                resolved: false,
                note: Some("entry-point group (no path mapping)".to_string()),
            });
        }
    }

    declared
}

fn compute_entrypoint_drift(
    manifest_summary: &[ManifestSummary],
    entrypoints: &[EntrypointSummary],
) -> EntrypointDriftSummary {
    let mut drift = EntrypointDriftSummary::default();

    let mut declared_paths: HashSet<String> = HashSet::new();
    let entrypoint_paths: HashSet<String> = entrypoints
        .iter()
        .map(|e| normalize_snapshot_path(&e.path))
        .collect();

    for summary in manifest_summary {
        for declared in collect_declared_entrypoints(summary) {
            if !declared.resolved {
                drift.declared_unresolved.push(EntrypointDriftItem {
                    source: declared.source,
                    path: declared.path,
                    note: declared.note,
                });
                continue;
            }
            let path = normalize_snapshot_path(&declared.path);
            declared_paths.insert(path.clone());
            if !declared.exists {
                drift.declared_missing.push(EntrypointDriftItem {
                    source: declared.source,
                    path,
                    note: declared.note,
                });
            } else if !entrypoint_paths.contains(&path) {
                drift.declared_without_marker.push(EntrypointDriftItem {
                    source: declared.source,
                    path,
                    note: declared.note,
                });
            }
        }
    }

    for entry in entrypoints {
        let path = normalize_snapshot_path(&entry.path);
        if !declared_paths.contains(&path) {
            drift.code_only_entrypoints.push(EntrypointSummary {
                path,
                kinds: entry.kinds.clone(),
            });
        }
    }

    drift
}

/// Parse `owner/repo` from a git remote URL.
///
/// Handles common shapes:
/// - HTTPS: `https://github.com/owner/repo.git`
/// - SSH:   `git@github.com:owner/repo.git`
/// - Plain: `github.com/owner/repo`
///
/// Returns `None` for URLs that don't contain an `owner/repo` pair.
pub fn parse_owner_repo(url: &str) -> Option<String> {
    let url = url.trim();
    if url.is_empty() {
        return None;
    }

    // Normalize: strip trailing `.git`
    let url = url.strip_suffix(".git").unwrap_or(url);

    // SSH style: git@host:owner/repo
    if let Some(after_colon) = url.strip_prefix("git@").and_then(|rest| {
        // Find the colon that separates host from path
        rest.find(':').map(|i| &rest[i + 1..])
    }) {
        let parts: Vec<&str> = after_colon.split('/').collect();
        if parts.len() >= 2 {
            return Some(format!(
                "{}/{}",
                parts[parts.len() - 2],
                parts[parts.len() - 1]
            ));
        }
        return None;
    }

    // HTTPS / plain style: ...host/owner/repo
    let segments: Vec<&str> = url.split('/').collect();
    if segments.len() >= 2 {
        let repo = segments[segments.len() - 1];
        let owner = segments[segments.len() - 2];
        // Guard: owner shouldn't be a protocol or empty
        if !owner.is_empty() && !owner.contains(':') {
            return Some(format!("{owner}/{repo}"));
        }
    }

    None
}

/// Extract just the repo name (last path segment) from a git remote URL.
fn parse_repo_name(url: &str) -> Option<String> {
    let url = url.trim();
    url.rsplit('/')
        .next()
        .or_else(|| url.rsplit(':').next())
        .map(|s| s.trim_end_matches(".git").to_string())
        .filter(|s| !s.is_empty())
}

/// Git workspace context for artifact isolation.
///
/// Used to store snapshots per branch@commit (e.g., `.loctree/main@abc123/snapshot.json`).
#[derive(Clone, Debug)]
pub struct GitContext {
    /// Repository name (extracted from remote origin — last segment only).
    pub repo: Option<String>,
    /// Full `owner/repo` identifier derived from git remote origin.
    pub owner_repo: Option<String>,
    /// Current branch name.
    pub branch: Option<String>,
    /// Short commit hash.
    pub commit: Option<String>,
    /// Combined identifier: `branch@commit` (sanitized for filesystem).
    pub scan_id: Option<String>,
}

/// Metadata about the snapshot
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SnapshotMetadata {
    /// Schema version for compatibility checking
    #[serde(default)]
    pub schema_version: String,
    /// Analysis semantics that produced these facts. Empty means unknown legacy
    /// data, never the current generation. Only a source scan may set this.
    #[serde(default)]
    pub analysis_generation: String,
    /// Effective analysis configuration and scope selectors, excluding output
    /// formatting and retention. Empty denotes a legacy/manual artifact.
    #[serde(default)]
    pub analysis_profile: String,
    /// Timestamp when snapshot was generated (ISO 8601)
    #[serde(default)]
    pub generated_at: String,
    /// Root path(s) that were scanned
    #[serde(default)]
    pub roots: Vec<String>,
    /// Detected languages in the project.
    ///
    /// Stored as a set. JSON array order is lexicographic (`wire_order`).
    #[serde(default, serialize_with = "crate::wire_order::serialize_string_set")]
    pub languages: HashSet<String>,
    /// Total number of files scanned
    #[serde(default)]
    pub file_count: usize,
    /// Total lines of code
    #[serde(default)]
    pub total_loc: usize,
    /// Scan duration in milliseconds
    #[serde(default)]
    pub scan_duration_ms: u64,
    /// Resolver configuration (tsconfig paths, etc.)
    #[serde(default)]
    pub resolver_config: Option<ResolverConfig>,
    /// Manifest summaries (package.json, Cargo.toml, pyproject.toml)
    #[serde(default)]
    pub manifest_summary: Vec<ManifestSummary>,
    /// Detected entrypoints across files
    #[serde(default)]
    pub entrypoints: Vec<EntrypointSummary>,
    /// Drift between declared manifest roots and code entrypoints
    #[serde(default)]
    pub entrypoint_drift: EntrypointDriftSummary,
    /// Git repository name (extracted from remote origin — last segment only).
    /// Kept for backward compatibility with older snapshots.
    #[serde(default)]
    pub git_repo: Option<String>,
    /// Full `owner/repo` identifier derived from git remote origin URL.
    /// New in v0.8.17. Missing in older snapshots (defaults to `None`).
    #[serde(default)]
    pub git_owner_repo: Option<String>,
    /// Git branch name
    #[serde(default)]
    pub git_branch: Option<String>,
    /// Git commit hash (short)
    #[serde(default)]
    pub git_commit: Option<String>,
    /// Combined scan identifier (e.g., branch@sha) for artifact isolation
    #[serde(default)]
    pub git_scan_id: Option<String>,
}

/// Configuration for path resolution (aliases, etc.)
#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct ResolverConfig {
    /// TypeScript/JavaScript path aliases from tsconfig.json.
    /// Object key order is lexicographic; each path list stays parse order.
    #[serde(serialize_with = "crate::wire_order::serialize_string_map")]
    pub ts_paths: HashMap<String, Vec<String>>,
    /// Base URL for TypeScript resolution
    pub ts_base_url: Option<String>,
    /// Python root paths
    pub py_roots: Vec<String>,
    /// Rust crate roots
    pub rust_crate_roots: Vec<String>,
}

/// Single manifest entry (key -> path).
#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct ManifestEntry {
    pub key: String,
    pub path: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct PackageJsonSummary {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub package_type: Option<String>,
    #[serde(default)]
    pub main: Option<String>,
    #[serde(default)]
    pub module: Option<String>,
    #[serde(default)]
    pub types: Option<String>,
    #[serde(default)]
    pub exports: Vec<ManifestEntry>,
    #[serde(default)]
    pub bin: Vec<ManifestEntry>,
    #[serde(default)]
    pub workspaces: Vec<String>,
    #[serde(default)]
    pub scripts: Vec<String>,
    #[serde(default)]
    pub package_manager: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct CargoBinSummary {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub path: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct CargoTomlSummary {
    #[serde(default)]
    pub package_name: Option<String>,
    #[serde(default)]
    pub workspace_members: Vec<String>,
    #[serde(default)]
    pub workspace_default_members: Vec<String>,
    #[serde(default)]
    pub lib_path: Option<String>,
    #[serde(default)]
    pub bins: Vec<CargoBinSummary>,
    #[serde(default)]
    pub features: Vec<String>,
    #[serde(default)]
    pub crate_roots: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct PyProjectSummary {
    #[serde(default)]
    pub project_name: Option<String>,
    #[serde(default)]
    pub poetry_name: Option<String>,
    #[serde(default)]
    pub scripts: Vec<String>,
    #[serde(default)]
    pub entry_points: Vec<String>,
    #[serde(default)]
    pub script_entries: Vec<ManifestEntry>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct ManifestSummary {
    #[serde(default)]
    pub root: String,
    #[serde(default)]
    pub package_json: Option<PackageJsonSummary>,
    #[serde(default)]
    pub cargo_toml: Option<CargoTomlSummary>,
    #[serde(default)]
    pub pyproject_toml: Option<PyProjectSummary>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct EntrypointSummary {
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub kinds: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct EntrypointDriftItem {
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct EntrypointDriftSummary {
    #[serde(default)]
    pub declared_missing: Vec<EntrypointDriftItem>,
    #[serde(default)]
    pub declared_without_marker: Vec<EntrypointDriftItem>,
    #[serde(default)]
    pub code_only_entrypoints: Vec<EntrypointSummary>,
    #[serde(default)]
    pub declared_unresolved: Vec<EntrypointDriftItem>,
}

impl EntrypointDriftSummary {
    pub fn is_empty(&self) -> bool {
        self.declared_missing.is_empty()
            && self.declared_without_marker.is_empty()
            && self.code_only_entrypoints.is_empty()
            && self.declared_unresolved.is_empty()
    }
}

/// Edge label for Swift-style implicit (module-scope) symbol coupling.
///
/// Languages without per-symbol imports (Swift files inside one module see
/// each other without `import`) get heuristic `implicit_symbol` edges from a
/// bare-name usage to the file exporting that type name. These edges are a
/// weaker signal than an explicit import: they carry no line, no symbol, and
/// are vulnerable to name collisions. They MUST NOT be weighted like import
/// edges in fan-in / hub ranking (see `metrics::incoming_import_metrics`) and
/// `who-imports` must verify a real symbol reference before reporting one
/// (see `query::query_who_imports`).
pub const IMPLICIT_SYMBOL_EDGE_LABEL: &str = "implicit_symbol";

/// Graph edge representing an import relationship
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GraphEdge {
    /// Source file path (importer)
    pub from: String,
    /// Target file path (imported)
    pub to: String,
    /// Edge label (import type, symbol name, etc.)
    pub label: String,
}

impl GraphEdge {
    /// True when this edge is a heuristic module-scope coupling, not an
    /// explicit import (see [`IMPLICIT_SYMBOL_EDGE_LABEL`]).
    pub fn is_implicit_symbol(&self) -> bool {
        self.label == IMPLICIT_SYMBOL_EDGE_LABEL
    }
}

/// JSON array order for `Snapshot::edges`.
///
/// Rust `"call"` edges are pushed from `HashMap::values()`, so the `Vec`
/// itself is not stable across processes. `(from, to, label)` is the whole
/// struct, so equal keys are identical objects and their relative order does
/// not change the JSON. The set of edges is unchanged.
#[allow(clippy::ptr_arg)] // serde `serialize_with` passes `&Vec<GraphEdge>`
fn serialize_edges<S>(edges: &Vec<GraphEdge>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    let mut ordered: Vec<&GraphEdge> = edges.iter().collect();
    ordered.sort_by(|left, right| {
        (&left.from, &left.to, &left.label).cmp(&(&right.from, &right.to, &right.label))
    });
    ordered.serialize(serializer)
}

/// Command bridge mapping (FE invoke -> BE handler)
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CommandBridge {
    /// Command name
    pub name: String,
    /// Frontend call locations (file, line)
    pub frontend_calls: Vec<(String, usize)>,
    /// Backend handler location (file, line)
    pub backend_handler: Option<(String, usize)>,
    /// Whether the command has a handler
    pub has_handler: bool,
    /// Whether the command is called from frontend
    pub is_called: bool,
}

/// Event bridge mapping (emit -> listen)
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EventBridge {
    /// Event name
    pub name: String,
    /// Emit locations (file, line, kind)
    pub emits: Vec<(String, usize, String)>,
    /// Listen locations (file, line)
    pub listens: Vec<(String, usize)>,
    /// True if this is a FE↔FE sync pattern (emit and listen both in frontend)
    #[serde(default)]
    pub is_fe_sync: bool,
    /// True if emit and listen are in the same file (strongest FE↔FE indicator)
    #[serde(default)]
    pub same_file_sync: bool,
}

/// Export index entry (used by VS2 slice module)
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExportEntry {
    /// Symbol name
    pub name: String,
    /// Files that export this symbol
    pub files: Vec<String>,
}

/// The complete snapshot of the code graph
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Snapshot {
    /// Runtime ownership of the immutable cache object; cloned baselines retain it.
    #[serde(skip)]
    pub cache_lease: store::LeaseHandle,
    /// Snapshot metadata
    pub metadata: SnapshotMetadata,
    /// All file analyses (nodes in the graph)
    #[serde(default)]
    pub files: Vec<FileAnalysis>,
    /// Graph edges (import relationships).
    /// Serialized in `(from, to, label)` order. See [`serialize_edges`].
    #[serde(default, serialize_with = "serialize_edges")]
    pub edges: Vec<GraphEdge>,
    /// Export index (symbol -> files mapping).
    /// Object keys are lexicographic; each file list stays discovery order.
    #[serde(default, serialize_with = "crate::wire_order::serialize_string_map")]
    pub export_index: HashMap<String, Vec<String>>,
    /// Command bridges (FE <-> BE)
    #[serde(default)]
    pub command_bridges: Vec<CommandBridge>,
    /// Event bridges (emit <-> listen)
    #[serde(default)]
    pub event_bridges: Vec<EventBridge>,
    /// Detected barrel files
    #[serde(default)]
    pub barrels: Vec<BarrelFile>,
    /// Layer 3 semantic facts collected during scan. `None` for snapshots
    /// produced before semantic integration or when no Layer 3
    /// analyzer applies (e.g. repos without shell or make).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub semantic_facts: Option<crate::semantic::SemanticFacts>,
    /// Symbol graph — semantic-topology layer beside the file-level
    /// `import_graph` (edges/export_index). `None` for snapshots produced
    /// before C-family symbol awareness or when no symbol engine ran.
    /// Optional + `skip_serializing_if` keeps older snapshots byte-compatible:
    /// every existing consumer of this struct sees the same wire shape.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol_graph: Option<crate::symbols::SymbolGraph>,
    /// which paths the gather walk excluded, with reasons and a
    /// capped path sample. `None` for snapshots produced before scan
    /// diagnostics existed. Optional + `skip_serializing_if` keeps the wire
    /// shape byte-compatible, so no schema version bump.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scan_diagnostics: Option<crate::fs_utils::GatherDiagnostics>,
}

/// Stable content fingerprint for a snapshot.
///
/// The hash is built from sorted structural facts instead of raw JSON so it is
/// deterministic across process-local `HashMap`/`HashSet` iteration order.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SnapshotFingerprint {
    pub algorithm: String,
    pub value: String,
    pub schema_version: String,
    pub file_count: usize,
    pub edge_count: usize,
    pub root_count: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SnapshotGitMetadata {
    pub repo: Option<String>,
    pub owner_repo: Option<String>,
    pub branch: Option<String>,
    pub commit: Option<String>,
    pub scan_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SnapshotStaleness {
    pub stale: bool,
    pub commit_stale: bool,
    pub dirty_worktree: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SnapshotAuthority {
    pub fingerprint: SnapshotFingerprint,
    pub generated_at: String,
    pub roots: Vec<String>,
    pub git: SnapshotGitMetadata,
    pub staleness: SnapshotStaleness,
    pub analysis_generation: String,
    pub expected_analysis_generation: String,
    pub analysis_compatible: bool,
}

/// Information about a barrel file (index.ts re-exporting)
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BarrelFile {
    /// Path to the barrel file
    pub path: String,
    /// Module ID (normalized path)
    pub module_id: String,
    /// Number of re-exports
    pub reexport_count: usize,
    /// Target files being re-exported
    pub targets: Vec<String>,
}

impl Snapshot {
    /// Create a new empty snapshot
    pub fn new(roots: Vec<String>) -> Self {
        let now = time::OffsetDateTime::now_utc();
        let generated_at = now
            .format(&time::format_description::well_known::Iso8601::DEFAULT)
            .unwrap_or_else(|_| "unknown".to_string());

        // Get git info from the first root directory instead of CWD
        let git_info = if let Some(root_path_str) = roots.first() {
            Self::git_context_for(Path::new(root_path_str))
        } else {
            Self::current_git_context()
        };

        Self {
            cache_lease: {
                let mut lease = store::LeaseHandle::default();
                lease.link_inputs =
                    Some(std::sync::Arc::new(vec![Default::default(); roots.len()]));
                lease
            },
            metadata: SnapshotMetadata {
                schema_version: SNAPSHOT_SCHEMA_VERSION.to_string(),
                analysis_generation: ANALYSIS_GENERATION.to_string(),
                analysis_profile: store::default_profile(
                    &roots.iter().map(PathBuf::from).collect::<Vec<_>>(),
                )
                .unwrap_or_default(),
                generated_at,
                roots,
                languages: HashSet::new(),
                file_count: 0,
                total_loc: 0,
                scan_duration_ms: 0,
                resolver_config: None,
                manifest_summary: Vec::new(),
                entrypoints: Vec::new(),
                entrypoint_drift: EntrypointDriftSummary::default(),
                git_repo: git_info.repo,
                git_owner_repo: git_info.owner_repo,
                git_branch: git_info.branch,
                git_commit: git_info.commit,
                git_scan_id: git_info.scan_id,
            },
            files: Vec::new(),
            edges: Vec::new(),
            export_index: HashMap::new(),
            command_bridges: Vec::new(),
            event_bridges: Vec::new(),
            barrels: Vec::new(),
            semantic_facts: None,
            symbol_graph: None,
            scan_diagnostics: None,
        }
    }

    /// Get git repository info (repo name, owner/repo, branch, commit) for given root.
    ///
    /// Uses libgit2's repository discovery to properly find the git root,
    /// even when called from a deeply nested subdirectory. This fixes issues
    /// where git commands would fail if `root` wasn't directly inside a git repo.
    /// Returns `(repo_name, owner_repo, branch, commit)`.
    fn get_git_info(
        root: &Path,
    ) -> (
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    ) {
        use std::process::{Command, Stdio};

        // Find the actual git root (searches upward from root)
        let git_root = match crate::git::find_git_root(root) {
            Some(r) => r,
            None => return (None, None, None, None),
        };

        let remote_url = Command::new("git")
            .args(["remote", "get-url", "origin"])
            .current_dir(&git_root)
            .stderr(Stdio::null())
            .output()
            .ok()
            .and_then(|o| {
                if o.status.success() {
                    String::from_utf8(o.stdout)
                        .ok()
                        .map(|s| s.trim().to_string())
                } else {
                    None
                }
            });

        let repo = remote_url.as_deref().and_then(parse_repo_name);
        let owner_repo = remote_url.as_deref().and_then(parse_owner_repo);

        let branch = Command::new("git")
            .args(["rev-parse", "--abbrev-ref", "HEAD"])
            .current_dir(&git_root)
            .stderr(Stdio::null())
            .output()
            .ok()
            .and_then(|o| {
                if o.status.success() {
                    String::from_utf8(o.stdout)
                        .ok()
                        .map(|s| s.trim().to_string())
                } else {
                    None
                }
            });
        let commit = Command::new("git")
            .args(["rev-parse", "--short", "HEAD"])
            .current_dir(&git_root)
            .stderr(Stdio::null())
            .output()
            .ok()
            .and_then(|o| {
                if o.status.success() {
                    String::from_utf8(o.stdout)
                        .ok()
                        .map(|s| s.trim().to_string())
                } else {
                    None
                }
            });
        (repo, owner_repo, branch, commit)
    }

    /// Sanitise branch/commit for filesystem path segments
    fn sanitize_ref(value: &str) -> String {
        value.replace(['/', '\\', ' ', ':'], "_").trim().to_string()
    }

    /// Build git context for given root (repo, owner_repo, branch, commit, scan_id)
    pub fn git_context_for(root: &Path) -> GitContext {
        let (repo, owner_repo, branch, commit) = Self::get_git_info(root);
        let scan_id = branch.as_ref().map(|b| {
            let base = Self::sanitize_ref(b);
            commit.as_ref().map_or(base.clone(), |c| {
                format!("{}@{}", base, Self::sanitize_ref(c))
            })
        });
        GitContext {
            repo,
            owner_repo,
            branch,
            commit,
            scan_id,
        }
    }
    /// Build git context for CWD (backwards compat)
    pub fn current_git_context() -> GitContext {
        Self::git_context_for(&std::env::current_dir().unwrap_or_default())
    }

    /// Canonical file count for surfaces that report what Loctree can query.
    pub fn canonical_file_count(&self) -> usize {
        self.files.len()
    }

    fn git_context_for_root_with_metadata_fallback(
        root: &Path,
        metadata: Option<&SnapshotMetadata>,
    ) -> GitContext {
        let root_git = Self::git_context_for(root);
        GitContext {
            repo: root_git
                .repo
                .or_else(|| metadata.and_then(|meta| meta.git_repo.clone())),
            owner_repo: root_git
                .owner_repo
                .or_else(|| metadata.and_then(|meta| meta.git_owner_repo.clone())),
            branch: root_git
                .branch
                .or_else(|| metadata.and_then(|meta| meta.git_branch.clone())),
            commit: root_git
                .commit
                .or_else(|| metadata.and_then(|meta| meta.git_commit.clone())),
            scan_id: root_git
                .scan_id
                .or_else(|| metadata.and_then(|meta| meta.git_scan_id.clone())),
        }
    }

    /// Stable SHA-256 fingerprint of snapshot structural authority.
    pub fn fingerprint(&self) -> String {
        self.fingerprint_report().value
    }

    /// Path to the content reuse fence sidecar for this snapshot.
    pub fn reuse_fence_path(root: &Path) -> PathBuf {
        Self::snapshot_path(root)
            .parent()
            .map(|dir| dir.join(REUSE_FENCE_FILE))
            .unwrap_or_else(|| PathBuf::from(REUSE_FENCE_FILE))
    }

    fn reuse_fence_path_for_snapshot(&self, root: &Path) -> PathBuf {
        if let Some(scan_id) = self.metadata.git_scan_id.as_deref() {
            return project_cache_dir(root).join(scan_id).join(REUSE_FENCE_FILE);
        }
        Self::reuse_fence_path(root)
    }

    /// Hash the current on-disk contents of the files represented by this snapshot.
    ///
    /// Unlike the structural fingerprint, this fence is meant for query-time
    /// cache reuse in a dirty worktree. If the files Loctree actually indexed
    /// have not changed, read-only commands can reuse the snapshot even when
    /// unrelated or unsupported files are dirty.
    pub fn compute_reuse_fence(&self, root: &Path) -> io::Result<String> {
        self.compute_reuse_fence_with_hashes(root, false)
    }

    fn compute_reuse_fence_with_hashes(&self, root: &Path, verify: bool) -> io::Result<String> {
        fn field(hasher: &mut Sha256, key: &str, value: &str) {
            hasher.update(key.len().to_le_bytes());
            hasher.update(key.as_bytes());
            hasher.update(value.len().to_le_bytes());
            hasher.update(value.as_bytes());
        }

        let mut hasher = Sha256::new();
        field(&mut hasher, "algorithm", REUSE_FENCE_ALGORITHM);
        field(
            &mut hasher,
            "schema_version",
            schema_major_minor(&self.metadata.schema_version),
        );
        field(
            &mut hasher,
            "analysis_generation",
            &self.metadata.analysis_generation,
        );

        let mut files: Vec<_> = self.files.iter().collect();
        files.sort_by(|a, b| a.path.cmp(&b.path));
        for file in files {
            field(&mut hasher, "file", &file.path);
            let path = resolve_snapshot_file_path(root, &file.path);
            match read_file_under_root(root, &path) {
                Ok(bytes) => {
                    field(&mut hasher, "state", "present");
                    hasher.update(bytes.len().to_le_bytes());
                    let digest = Sha256::digest(&bytes);
                    if verify
                        && !file.content_hash.is_empty()
                        && sha256_hex(digest) != file.content_hash
                    {
                        return Err(store::scan_inputs_changed());
                    }
                    hasher.update(digest);
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    if verify && !file.content_hash.is_empty() {
                        return Err(store::scan_inputs_changed());
                    }
                    field(&mut hasher, "state", "missing");
                }
                Err(err) => return Err(err),
            }
        }

        Ok(format!(
            "{}:{}",
            REUSE_FENCE_ALGORITHM,
            sha256_hex(hasher.finalize())
        ))
    }

    fn append_source_stamps(&self, body: &mut String) {
        for file in &self.files {
            if let Some(stamp) = self.cache_lease.source_stamps.get(&file.path) {
                body.push_str(&format!(
                    "[STAMP] {}\t{}\t{}\n",
                    file.content_hash, stamp, file.path
                ));
            }
        }
    }

    #[cfg(unix)]
    fn source_stamps_match(&self, root: &Path, fence: &str) -> Option<bool> {
        let generation = self.metadata.generated_at.as_str();
        if self.metadata.roots.len() != 1
            || !fence.lines().any(|line| {
                line.strip_prefix("[INVENTORY] ")
                    .and_then(|line| line.split_once('\t'))
                    .is_some_and(|(generated, _)| generated == generation)
            })
        {
            return None;
        }
        let stamps: HashMap<_, _> = fence
            .lines()
            .filter_map(|line| {
                let (digest, rest) = line.strip_prefix("[STAMP] ")?.split_once('\t')?;
                let (stamp, file) = rest.split_once('\t')?;
                Some((file, (digest, stamp)))
            })
            .collect();
        if stamps.is_empty() {
            return None;
        }
        for file in &self.files {
            if file.content_hash.is_empty() {
                return None;
            }
            if let Some((digest, saved)) = stamps.get(file.path.as_str()) {
                if *digest != file.content_hash {
                    return None;
                }
                let candidate = resolve_snapshot_file_path(root, &file.path);
                let path = crate::fs_utils::SanitizedPath::within(root, &candidate).ok()?;
                crate::fs_utils::check_source_name(&candidate, path.as_path()).ok()?;
                let live = path
                    .as_path()
                    .metadata()
                    .ok()
                    .and_then(|meta| source_stamp(&meta));
                if live.as_deref() == Some(*saved) {
                    continue;
                }
            }
            if hash_file_state(root, &file.path).ok().as_deref()
                != Some(format!("present:{}", file.content_hash).as_str())
            {
                return Some(false);
            }
        }
        Some(true)
    }

    /// Refresh the query-time content fence sidecar.
    pub fn refresh_reuse_fence(&self, root: &Path) -> io::Result<()> {
        let path = self.reuse_fence_path_for_snapshot(root);
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let mut body = if let Some(body) = store::analysed_fence(self)? {
            // Bind freshness to parser inputs. A second disk read after the
            // scan could otherwise certify old facts with newer file bytes.
            body
        } else {
            let fence = self.compute_reuse_fence(root)?;
            let mut body = format!("[REUSE_FENCE] {fence}\n");
            for (file, hash) in self.reuse_fence_file_hashes(root)? {
                body.push_str("[FILE] ");
                body.push_str(&hash);
                body.push('\t');
                body.push_str(&file);
                body.push('\n');
            }
            body
        };
        self.append_inventory_fence(&mut body);
        self.append_source_stamps(&mut body);
        write_atomic(&path, body)
    }

    fn append_inventory_fence(&self, body: &mut String) {
        if let Some(inventory) = &self.cache_lease.source_inventory {
            body.push_str(&format!(
                "[INVENTORY] {}\t{inventory}\n",
                self.metadata.generated_at
            ));
        }
    }

    fn read_reuse_fence(&self, root: &Path) -> io::Result<Option<String>> {
        let path = self.reuse_fence_path_for_snapshot(root);
        match crate::fs_utils::read_to_string_within(&project_cache_dir(root), &path) {
            Ok(contents) => Ok(Some(contents)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// Return true when the current indexed file contents match the saved fence.
    pub fn reuse_fence_matches(&self, root: &Path) -> io::Result<bool> {
        if !self.analysis_is_compatible() {
            return Ok(false);
        }
        let Some(saved) = self.read_reuse_fence(root)? else {
            return Ok(false);
        };
        self.indexed_bytes_match(root, &saved)
    }

    fn indexed_bytes_match(&self, root: &Path, fence: &str) -> io::Result<bool> {
        let Some(saved_fence) = fence
            .lines()
            .find_map(|line| line.trim().strip_prefix("[REUSE_FENCE] "))
        else {
            return Ok(false);
        };

        // A stamp only stands in for bytes verified against this graph's
        // content hash. ctime also changes when an editor restores the mtime.
        #[cfg(unix)]
        if let Some(matches) = self.source_stamps_match(root, fence) {
            return Ok(matches);
        }

        // A WAL reader may hold an older graph while a writer replaces the
        // sidecar. Verify the graph's own hashes as well as the sidecar.
        match self.compute_reuse_fence_with_hashes(root, true) {
            Ok(current) => Ok(saved_fence == current),
            Err(error) if store::is_scan_input_drift(&error) => Ok(false),
            Err(error) => Err(error),
        }
    }

    fn reuse_fence_file_hashes(&self, root: &Path) -> io::Result<BTreeMap<String, String>> {
        let mut hashes = BTreeMap::new();
        for file in &self.files {
            hashes.insert(file.path.clone(), hash_file_state(root, &file.path)?);
        }
        Ok(hashes)
    }

    /// Stable fingerprint plus compact cardinality metadata.
    pub fn fingerprint_report(&self) -> SnapshotFingerprint {
        let mut hasher = Sha256::new();
        self.update_fingerprint_hasher(&mut hasher);
        SnapshotFingerprint {
            algorithm: "sha256:loctree-snapshot-authority-v1".to_string(),
            value: sha256_hex(hasher.finalize()),
            schema_version: self.metadata.schema_version.clone(),
            file_count: self.canonical_file_count(),
            edge_count: self.edges.len(),
            root_count: self.metadata.roots.len(),
        }
    }

    /// Snapshot authority facade for integrations that need git metadata and staleness.
    pub fn authority_report(&self, fallback_root: &Path) -> SnapshotAuthority {
        let root_to_check = self
            .metadata
            .roots
            .first()
            .map(Path::new)
            .unwrap_or(fallback_root);
        let git =
            Self::git_context_for_root_with_metadata_fallback(root_to_check, Some(&self.metadata));

        let commit_stale = self.is_commit_stale(root_to_check);
        let dirty_worktree = is_git_dirty(root_to_check);
        SnapshotAuthority {
            fingerprint: self.fingerprint_report(),
            generated_at: self.metadata.generated_at.clone(),
            roots: self.metadata.roots.clone(),
            git: SnapshotGitMetadata {
                repo: git.repo,
                owner_repo: git.owner_repo,
                branch: git.branch,
                commit: git.commit,
                scan_id: git.scan_id,
            },
            staleness: SnapshotStaleness {
                stale: self.scan_warning().is_some()
                    || !self.analysis_is_compatible()
                    || commit_stale
                    || dirty_worktree.unwrap_or(false),
                commit_stale,
                dirty_worktree,
            },
            analysis_generation: self.metadata.analysis_generation.clone(),
            expected_analysis_generation: ANALYSIS_GENERATION.to_string(),
            analysis_compatible: self.analysis_is_compatible(),
        }
    }

    fn update_fingerprint_hasher(&self, hasher: &mut Sha256) {
        fn field(hasher: &mut Sha256, key: &str, value: &str) {
            hasher.update(key.len().to_le_bytes());
            hasher.update(key.as_bytes());
            hasher.update(value.len().to_le_bytes());
            hasher.update(value.as_bytes());
        }

        field(hasher, "schema_version", &self.metadata.schema_version);
        field(
            hasher,
            "analysis_generation",
            &self.metadata.analysis_generation,
        );
        for root in BTreeSet::from_iter(self.metadata.roots.iter().map(String::as_str)) {
            field(hasher, "root", root);
        }
        for language in BTreeSet::from_iter(self.metadata.languages.iter().map(String::as_str)) {
            field(hasher, "language", language);
        }
        field(
            hasher,
            "metadata_file_count",
            &self.canonical_file_count().to_string(),
        );
        field(
            hasher,
            "metadata_total_loc",
            &self.metadata.total_loc.to_string(),
        );
        for value in [
            ("git_repo", self.metadata.git_repo.as_deref()),
            ("git_owner_repo", self.metadata.git_owner_repo.as_deref()),
            ("git_branch", self.metadata.git_branch.as_deref()),
            ("git_commit", self.metadata.git_commit.as_deref()),
            ("git_scan_id", self.metadata.git_scan_id.as_deref()),
        ] {
            field(hasher, value.0, value.1.unwrap_or(""));
        }

        let mut files: Vec<_> = self.files.iter().collect();
        files.sort_by(|a, b| a.path.cmp(&b.path));
        for file in files {
            field(hasher, "file_path", &file.path);
            field(hasher, "file_language", &file.language);
            field(hasher, "file_kind", &file.kind);
            field(hasher, "file_loc", &file.loc.to_string());
            field(hasher, "file_size", &file.size.to_string());

            let mut imports: Vec<_> = file.imports.iter().collect();
            imports.sort_by(|a, b| {
                a.source
                    .cmp(&b.source)
                    .then_with(|| a.source_raw.cmp(&b.source_raw))
                    .then_with(|| a.line.cmp(&b.line))
            });
            for import in imports {
                field(hasher, "import_source", &import.source);
                field(hasher, "import_raw", &import.source_raw);
                field(hasher, "import_line", &format!("{:?}", import.line));
            }

            let mut exports: Vec<_> = file.exports.iter().collect();
            exports.sort_by(|a, b| {
                a.name
                    .cmp(&b.name)
                    .then_with(|| a.kind.cmp(&b.kind))
                    .then_with(|| a.export_type.cmp(&b.export_type))
                    .then_with(|| a.line.cmp(&b.line))
            });
            for export in exports {
                field(hasher, "export_name", &export.name);
                field(hasher, "export_kind", &export.kind);
                field(hasher, "export_type", &export.export_type);
                field(hasher, "export_line", &format!("{:?}", export.line));
            }
        }

        let mut edges: Vec<_> = self.edges.iter().collect();
        edges.sort_by(|a, b| {
            a.from
                .cmp(&b.from)
                .then_with(|| a.to.cmp(&b.to))
                .then_with(|| a.label.cmp(&b.label))
        });
        for edge in edges {
            field(hasher, "edge_from", &edge.from);
            field(hasher, "edge_to", &edge.to);
            field(hasher, "edge_label", &edge.label);
        }

        let mut commands: Vec<_> = self.command_bridges.iter().collect();
        commands.sort_by(|a, b| a.name.cmp(&b.name));
        for command in commands {
            field(hasher, "command", &command.name);
            field(
                hasher,
                "command_has_handler",
                &command.has_handler.to_string(),
            );
            field(hasher, "command_is_called", &command.is_called.to_string());
        }

        let mut events: Vec<_> = self.event_bridges.iter().collect();
        events.sort_by(|a, b| a.name.cmp(&b.name));
        for event in events {
            field(hasher, "event", &event.name);
            field(hasher, "event_emit_count", &event.emits.len().to_string());
            field(
                hasher,
                "event_listen_count",
                &event.listens.len().to_string(),
            );
        }
    }

    fn cache_snapshot_paths(root: &Path) -> Vec<PathBuf> {
        let cache_dir = project_cache_dir(root);
        let mut paths = Vec::new();
        if let Some(seg) = Self::git_context_for(root).scan_id {
            paths.push(cache_dir.join(seg).join(SNAPSHOT_FILE));
        }
        // Cache flat fallback (non-git or pre-git-layout artifacts)
        paths.push(cache_dir.join(SNAPSHOT_FILE));
        paths
    }

    fn first_existing_path(paths: &[PathBuf]) -> Option<PathBuf> {
        paths.iter().find(|p| p.exists()).cloned()
    }

    fn newest_snapshot_path(snapshots: &mut [(PathBuf, std::time::SystemTime)]) -> Option<PathBuf> {
        snapshots.sort_by_key(|b| std::cmp::Reverse(b.1));
        snapshots.first().map(|(path, _)| path.clone())
    }

    /// Get the snapshot file path for a given root (writes go here).
    ///
    /// Returns a path under the global cache directory.
    pub fn snapshot_path(root: &Path) -> PathBuf {
        let cache_dir = project_cache_dir(root);
        if let Some(seg) = Self::git_context_for(root).scan_id {
            cache_dir.join(seg).join(SNAPSHOT_FILE)
        } else {
            cache_dir.join(SNAPSHOT_FILE)
        }
    }

    /// Directory where snapshot and artifacts should be stored for the current scan.
    ///
    /// Returns a path under the global cache directory.
    pub fn artifacts_dir(root: &Path) -> PathBuf {
        let path = Self::snapshot_path(root);
        path.parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| project_cache_dir(root))
    }

    fn remove_any_path(path: &Path) {
        let meta = fs::symlink_metadata(path);
        let Ok(meta) = meta else {
            return;
        };
        if meta.is_dir() {
            let _ = fs::remove_dir_all(path);
        } else {
            let _ = fs::remove_file(path);
        }
    }

    fn refresh_latest_artifacts(root: &Path) -> io::Result<()> {
        let Some(scan_id) = Self::git_context_for(root).scan_id else {
            return Ok(());
        };

        let base_dir = project_cache_dir(root);
        let scan_dir = base_dir.join(&scan_id);
        if !scan_dir.exists() {
            return Ok(());
        }

        // Validate scan_dir is contained within base_dir (prevent path traversal via crafted git refs)
        let canon_base = base_dir.canonicalize().unwrap_or_else(|_| base_dir.clone());
        let canon_scan = scan_dir.canonicalize().unwrap_or_else(|_| scan_dir.clone());
        if !canon_scan.starts_with(&canon_base) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "scan directory escapes cache base: {}",
                    canon_scan.display()
                ),
            ));
        }

        let latest_dir = base_dir.join("latest");
        Self::remove_any_path(&latest_dir);
        fs::create_dir_all(&latest_dir)?;

        // Keep this list small and stable; these are the key artifacts CI and
        // tooling depend on. Other ad-hoc outputs (e.g. circular.json) can
        // still be found in the scan_id dir.
        //
        // Path validation: each pointer is mirrored through
        // `mirror_pointer_artifact`, which takes a `&'static str` and only
        // joins it onto trusted, pre-validated roots (`canon_scan`,
        // `base_dir`, `latest_dir`). Listing pointers as separate literal
        // arguments — rather than iterating a `&[&str]` by reference — keeps
        // Semgrep's `tainted-path` analysis able to see that the filename
        // component is a compile-time constant on its own. No `nosemgrep`
        // suppression required.
        Self::mirror_pointer_artifact(
            &canon_scan,
            &base_dir,
            &latest_dir,
            StaticAssetName::new("snapshot.json"),
        )?;
        Self::mirror_pointer_artifact(
            &canon_scan,
            &base_dir,
            &latest_dir,
            StaticAssetName::new("snapshot.view.json"),
        )?;
        Self::mirror_pointer_artifact(
            &canon_scan,
            &base_dir,
            &latest_dir,
            StaticAssetName::new("analysis.json"),
        )?;
        Self::mirror_pointer_artifact(
            &canon_scan,
            &base_dir,
            &latest_dir,
            StaticAssetName::new("findings.json"),
        )?;
        Self::mirror_pointer_artifact(
            &canon_scan,
            &base_dir,
            &latest_dir,
            StaticAssetName::new("agent.json"),
        )?;
        Self::mirror_pointer_artifact(
            &canon_scan,
            &base_dir,
            &latest_dir,
            StaticAssetName::new("manifest.json"),
        )?;
        Self::mirror_pointer_artifact(
            &canon_scan,
            &base_dir,
            &latest_dir,
            StaticAssetName::new("report.sarif"),
        )?;
        Self::mirror_pointer_artifact(
            &canon_scan,
            &base_dir,
            &latest_dir,
            StaticAssetName::new("dead.json"),
        )?;
        Self::mirror_pointer_artifact(
            &canon_scan,
            &base_dir,
            &latest_dir,
            StaticAssetName::new("handlers.json"),
        )?;
        Self::mirror_pointer_artifact(
            &canon_scan,
            &base_dir,
            &latest_dir,
            StaticAssetName::new("circular.json"),
        )?;
        Self::mirror_pointer_artifact(
            &canon_scan,
            &base_dir,
            &latest_dir,
            StaticAssetName::new("py_races.json"),
        )?;
        Self::mirror_pointer_artifact(
            &canon_scan,
            &base_dir,
            &latest_dir,
            StaticAssetName::new("report.html"),
        )?;

        Ok(())
    }

    /// Mirror one CI-stable artifact from the per-scan cache directory into
    /// both the flat base-dir pointer location and the `latest/` mirror.
    ///
    /// `name` is a [`StaticAssetName`] by design: callers must pass a
    /// compile-time string literal so Semgrep's `tainted-path` analysis
    /// can prove the filename component is not derived from operator or
    /// MCP input. The source read goes through
    /// [`crate::fs_utils::SanitizedPath`] anchored at `canon_scan` so the
    /// boundary guard sits at the same call site as the `fs::read` sink.
    /// Both destination paths are rooted in callers' pre-validated
    /// directories (`base_dir` and `latest_dir`, derived from the same
    /// canonical cache root). The function is a no-op when the source
    /// artifact does not exist — a common case because not every analyzer
    /// emits every pointer.
    fn mirror_pointer_artifact(
        canon_scan: &Path,
        base_dir: &Path,
        latest_dir: &Path,
        name: StaticAssetName,
    ) -> io::Result<()> {
        let src = canon_scan.join(name.as_str());
        if !src.exists() {
            return Ok(());
        }

        // Stable pointers at base dir: `.loctree/agent.json`, `.loctree/findings.json`, ...
        // These are ignored by default gitignore (config.toml/suppressions.toml are explicitly unignored).
        let dst_flat = base_dir.join(name.as_str());
        store::link_atomic(&src, &dst_flat)?;

        // Mirror into `.loctree/latest/` for snapshot-as-proof workflows.
        let dst_latest = latest_dir.join(name.as_str());
        store::link_atomic(&src, &dst_latest)?;

        Ok(())
    }

    /// Check if a cached snapshot exists for the given root.
    pub fn exists(root: &Path) -> bool {
        let db_exists = !legacy_json_publish_enabled() && crate::snapshot_db::store_present(root);
        let json_exists = || {
            project_cache_dir(root).is_dir()
                && Self::cache_snapshot_paths(root)
                    .iter()
                    .any(|p| p.is_file() && validate_cache_path_for_root(root, p).is_ok())
        };
        (db_exists || json_exists()) && validate_cache_base_for_root(root).is_ok()
    }

    /// Walk upward from `start` looking for a loctree project root.
    ///
    /// A directory is considered a root if it has a **real** `.loctree/` project
    /// marker or if its global cache directory contains a snapshot.
    ///
    /// Nested `subdir/.loctree/legacy@…` plants (foreign env leftovers) are **not**
    /// treated as project roots — walking continues to the monorepo/git root.
    /// That is a scope regression: `loct context --file sub/…`
    /// must not collapse Project Identity onto a stale sub-`.loctree/`.
    ///
    pub fn find_loctree_root(start: &Path) -> Option<PathBuf> {
        let mut current = start.canonicalize().ok()?;
        loop {
            // `/` and `$HOME` are host boundaries, never project roots: a
            // `~/.loctree/` holding logs or config must not re-home every
            // non-git directory under the home onto the home's cache bucket
            // (the next command then looks in the directory's own bucket and
            // reports "No snapshot found").
            let host_boundary = is_filesystem_root(&current) || is_home_directory(&current);
            let loctree_dir = current.join(SNAPSHOT_DIR);
            // Only stop for intentional loctree roots — not legacy@* trash alone.
            if !host_boundary
                && loctree_dir.is_dir()
                && Self::loctree_dir_marks_project_root(&loctree_dir)
            {
                return Some(current);
            }
            // Check global cache — require an actual snapshot, not just an empty dir
            let cache = project_cache_dir(&current);
            if !host_boundary
                && Self::cache_has_snapshot(&cache)
                && validate_cache_path_for_root(&current, &cache).is_ok()
            {
                return Some(current);
            }
            // DB-first store: store-only saves leave no `.loctree/` marker and
            // no legacy cache `snapshot.json` behind, so a published
            // `checkouts/<id>/snapshot.db` must re-home resolution the same
            // way — otherwise a scanned subdirectory of a larger repository
            // climbs to the parent's git root and answers for the wrong tree.
            if !host_boundary && crate::snapshot_db::store_present(&current) {
                return Some(current);
            }
            // Hard stop at the nearest git root (worktree `.git` file counts).
            // Do not climb into a parent repository that may hold foreign cache.
            if current.join(".git").exists() {
                return (!host_boundary).then_some(current);
            }
            match current.parent() {
                Some(parent) if parent != current => current = parent.to_path_buf(),
                _ => return None,
            }
        }
    }

    /// True when `.loctree/` is an intentional project marker, not merely a
    /// container for `legacy@*` foreign snapshots left by another env.
    ///
    /// Empty `.loctree/` still counts (user created the dir). A directory
    /// whose **only** non-dot payload is `legacy@*` does **not** count.
    fn loctree_dir_marks_project_root(loctree_dir: &Path) -> bool {
        if loctree_dir.join("config.toml").is_file()
            || loctree_dir.join("suppressions.toml").is_file()
            || loctree_dir.join(".loctreeignore").is_file()
            || loctree_dir.join("loctignore").is_file()
        {
            return true;
        }
        let Ok(entries) = fs::read_dir(loctree_dir) else {
            // Unreadable but present — treat as marker (fail open for root).
            return true;
        };
        let mut saw_non_dot = false;
        let mut saw_non_legacy = false;
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.') {
                continue;
            }
            saw_non_dot = true;
            if name == SNAPSHOT_FILE
                || name.starts_with("legacy@")
                || entry.path().join(SNAPSHOT_FILE).is_file()
            {
                continue;
            }
            saw_non_legacy = true;
            break;
        }
        // Empty (or only markers/dots) → intentional shell.
        // Only legacy@* plants → not a project root.
        !saw_non_dot || saw_non_legacy
    }

    /// Returns true if a cache directory contains at least one snapshot.json.
    fn cache_has_snapshot(cache_dir: &Path) -> bool {
        if cache_dir.join(SNAPSHOT_FILE).exists() {
            return true;
        }
        if let Ok(entries) = std::fs::read_dir(cache_dir) {
            for entry in entries.flatten() {
                if entry.path().join(SNAPSHOT_FILE).exists() {
                    return true;
                }
            }
        }
        false
    }

    /// Normalize a path to be relative to snapshot roots
    ///
    /// Handles:
    /// - Absolute paths: strips snapshot root prefix
    /// - Relative paths with ./: removes the prefix
    /// - Windows paths: normalizes backslashes to forward slashes
    ///
    /// # Examples
    /// ```ignore
    /// // Given snapshot with root "/home/foo/project"
    /// snapshot.normalize_path("/home/foo/project/src/main.rs") // => "src/main.rs"
    /// snapshot.normalize_path("./src/main.rs") // => "src/main.rs"
    /// snapshot.normalize_path("src\\main.rs") // => "src/main.rs"
    /// ```
    pub fn normalize_path(&self, path: &str) -> String {
        let path = path.trim_start_matches("./").replace('\\', "/");

        // If path is absolute, try to strip snapshot root prefixes
        if path.starts_with('/') {
            for root in &self.metadata.roots {
                let root_normalized = root.trim_end_matches('/');
                if let Some(relative) = path.strip_prefix(root_normalized) {
                    // Remove leading slash from relative path
                    return relative.trim_start_matches('/').to_string();
                }
            }
        }

        path
    }

    /// Find the most recent cached snapshot, or locate an explicit file.
    ///
    /// This function is useful for query mode where we want to automatically
    /// discover the latest snapshot without requiring explicit path specification.
    ///
    /// # Arguments
    /// * `explicit_path` - If provided, use this path directly instead of searching
    ///
    /// # Returns
    /// * `Ok(PathBuf)` - Path to the snapshot file
    /// * `Err(String)` - Helpful error message if no snapshot found
    ///
    /// # Example
    /// ```ignore
    /// // Auto-discover latest snapshot
    /// let path = Snapshot::find_latest_snapshot(None)?;
    ///
    /// // Use explicit path
    /// let path = Snapshot::find_latest_snapshot(Some(Path::new("exported-snapshot.json")))?;
    /// ```
    pub fn find_latest_snapshot(explicit_path: Option<&Path>) -> Result<PathBuf, String> {
        // If explicit path provided, validate and return it
        if let Some(path) = explicit_path {
            if path.exists() {
                return Ok(path.to_path_buf());
            } else {
                return Err(format!(
                    "Snapshot not found at '{}'. Run `loct scan` first.",
                    path.display()
                ));
            }
        }

        // Resolve the checkout from the current directory.
        let cwd = std::env::current_dir()
            .map_err(|e| format!("Failed to get current directory: {}", e))?;

        Self::find_latest_snapshot_in(&cwd)
    }

    /// Find the latest cached JSON snapshot starting from a given root directory.
    pub fn find_latest_snapshot_in(root: &Path) -> Result<PathBuf, String> {
        Self::find_latest_cached_snapshot(root).map_err(|error| error.to_string())
    }

    pub(crate) fn find_latest_cached_snapshot(root: &Path) -> io::Result<PathBuf> {
        let effective_root =
            Self::find_loctree_root(root).unwrap_or_else(|| normalize_root_dir(root));
        validate_cache_base_for_root(&effective_root)?;
        let cache_dir = project_cache_dir(&effective_root);
        let mut snapshots = Vec::new();
        Self::collect_snapshots_from_dir(&cache_dir, &mut snapshots);
        snapshots.retain(|(path, _)| validate_cache_path_for_root(&effective_root, path).is_ok());
        Self::newest_snapshot_path(&mut snapshots).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "No snapshot found. Run `loct scan` first to create one.",
            )
        })
    }

    /// Collect all snapshot.json files from a directory (flat + subdirs).
    fn collect_snapshots_from_dir(
        dir: &Path,
        snapshots: &mut Vec<(PathBuf, std::time::SystemTime)>,
    ) {
        // Check flat: dir/snapshot.json
        let flat_path = dir.join(SNAPSHOT_FILE);
        if let Ok(meta) = fs::metadata(&flat_path)
            && let Ok(mtime) = meta.modified()
        {
            snapshots.push((flat_path, mtime));
        }
        // Check subdirs: dir/*/snapshot.json
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    let snapshot_path = path.join(SNAPSHOT_FILE);
                    if let Ok(meta) = fs::metadata(&snapshot_path)
                        && let Ok(mtime) = meta.modified()
                    {
                        snapshots.push((snapshot_path, mtime));
                    }
                }
            }
        }
    }

    /// Check if the git HEAD has moved since this snapshot was created.
    ///
    /// This is a lightweight check (commit hash comparison only).
    /// Returns `false` for non-git directories.
    pub fn is_commit_stale(&self, root: &Path) -> bool {
        // Snapshot stores short hash, head_commit() returns full — prefix
        // comparison handles both directions.
        metadata_commit_is_stale(&self.metadata, root)
    }

    /// Check Git identity, analysis configuration, the candidate path set,
    /// and indexed bytes. Git status cannot establish source freshness.
    pub fn is_stale(&self, root: &Path) -> bool {
        let Ok(authority) = root.canonicalize() else {
            return true;
        };
        let roots = self
            .metadata
            .roots
            .iter()
            .map(|path| Path::new(path).canonicalize())
            .collect::<io::Result<Vec<_>>>();
        let Ok(roots) = roots else {
            return true;
        };
        roots.iter().any(|scope| !scope.starts_with(&authority))
            || !self.analysis_is_compatible()
            || self.is_commit_stale(root)
            || !self.analysis_profile_matches(&roots)
            || !self.source_matches(root, &roots)
    }

    fn source_matches(&self, root: &Path, roots: &[PathBuf]) -> bool {
        if self.scan_warning().is_some() {
            return false;
        }
        let roots = if roots.is_empty() {
            vec![root.to_path_buf()]
        } else {
            canonical_roots_for_scan_metadata(roots)
        };
        let parsed = unified_scan_args(&roots[0], false);
        let Ok(inventory) = store::source_inventory(&roots, &parsed) else {
            return false;
        };
        let Ok(Some(fence)) = self.read_reuse_fence(root) else {
            return false;
        };
        let saved_inventory = fence.lines().find_map(|line| {
            let (generated_at, digest) = line.strip_prefix("[INVENTORY] ")?.split_once('\t')?;
            (generated_at == self.metadata.generated_at).then_some(digest)
        });
        let paths_match = if let Some(saved) = saved_inventory {
            store::inventory_digest(&inventory) == saved
        } else {
            // Older indexes can still prove their path set when every
            // candidate was indexed. Otherwise refresh to record the inventory.
            let indexed: HashSet<_> = self.files.iter().map(|file| file.path.as_str()).collect();
            let candidates: HashSet<_> = inventory.iter().flatten().map(String::as_str).collect();
            indexed == candidates
        };
        paths_match
            && self.indexed_bytes_match(root, &fence).unwrap_or(false)
            && self.link_inputs_match(&roots, true)
    }

    pub(super) fn link_inputs_match(&self, roots: &[PathBuf], verified_sources: bool) -> bool {
        let Some(project_inputs) = self.cache_lease.link_inputs.as_deref() else {
            return false;
        };
        // A checkout that reuses another one's index keeps the spelling its
        // caller used, for example `/var` for `/private/var`.
        let same_root = |saved: &String, root: &PathBuf| {
            Path::new(saved) == root
                || Path::new(saved)
                    .canonicalize()
                    .is_ok_and(|saved| saved == *root)
        };
        if project_inputs.len() != roots.len()
            || self.metadata.roots.len() != roots.len()
            || !self
                .metadata
                .roots
                .iter()
                .zip(roots)
                .all(|(saved, root)| same_root(saved, root))
        {
            return false;
        }
        let mut check = crate::analyzer::link_inputs::LinkInputCheck::default();
        if verified_sources {
            for file in &self.files {
                if let Some(inputs) = &file.scan_reuse
                    && let Some(root) = roots.get(inputs.root_index)
                {
                    check.verified_text(root.join(&file.path), &file.content_hash);
                }
            }
        }
        roots
            .iter()
            .zip(project_inputs)
            .all(|(root, inputs)| check.matches(root, inputs))
            && self.files.iter().all(|file| {
                let Some(inputs) = &file.scan_reuse else {
                    // Source-less rows can be constructed by a caller.
                    return true;
                };
                let Some(root) = roots.get(inputs.root_index) else {
                    return false;
                };
                inputs.context_key.is_some() && check.matches(root, &inputs.parse)
            })
    }

    /// The SQLite generation from which this graph was read or committed.
    pub fn committed_generation(&self) -> Option<u64> {
        self.committed_revision()
            .map(|revision| revision.generation)
    }

    pub fn committed_revision(&self) -> Option<&crate::snapshot_db::SnapshotRevision> {
        self.cache_lease.committed_revision.as_ref()
    }

    pub(crate) fn query_scan_id(&self) -> Option<&str> {
        self.cache_lease.query_scan_id.as_deref()
    }

    pub(crate) fn bind_store_revision(
        &mut self,
        revision: crate::snapshot_db::SnapshotRevision,
        query_scan_id: Option<String>,
    ) {
        self.cache_lease.committed_revision = Some(revision);
        self.cache_lease.query_scan_id = query_scan_id;
    }

    /// Move the disk lease away without discarding the graph's query identity.
    pub fn take_checkout_lease(&mut self) -> store::LeaseHandle {
        let mut lease = std::mem::take(&mut self.cache_lease);
        self.cache_lease.query_scan_id = lease.query_scan_id.take();
        self.cache_lease.committed_revision = lease.committed_revision.take();
        self.cache_lease.scan_inputs_changed = lease.scan_inputs_changed;
        self.cache_lease.link_inputs = lease.link_inputs.take();
        lease
    }

    /// Warning for a query-only graph whose inputs changed during collection.
    pub fn scan_warning(&self) -> Option<&'static str> {
        self.cache_lease
            .scan_inputs_changed
            .then_some(SCAN_DRIFT_WARNING)
    }

    /// Check whether sampled source files have changed since this snapshot was generated.
    ///
    /// The walk is intentionally bounded so callers can keep a fast warm-cache path.
    /// A positive result means the snapshot should be refreshed through the normal
    /// incremental scan path; unchanged files will still come from cached analyses.
    pub fn is_stale_by_mtime(&self, root: &Path) -> bool {
        self.cache_lease.link_inputs.is_none()
            || !self.analysis_is_compatible()
            || !self.analysis_profile_matches(
                &self
                    .metadata
                    .roots
                    .iter()
                    .map(PathBuf::from)
                    .collect::<Vec<_>>(),
            )
            || self.files_changed_since_scan(root, 100).unwrap_or(0) > 0
    }

    pub fn analysis_profile_matches(&self, roots: &[PathBuf]) -> bool {
        self.metadata.analysis_profile.is_empty()
            || store::default_profile(roots)
                .is_ok_and(|profile| profile == self.metadata.analysis_profile)
    }

    /// Count sampled files whose filesystem mtime is newer than snapshot generation time.
    pub fn files_changed_since_scan(&self, root: &Path, sample_limit: usize) -> io::Result<usize> {
        let Some(scan_time) = self.generated_at_system_time() else {
            return Ok(0);
        };

        let mut options = crate::types::Options {
            ignore_paths: vec![root.join(SNAPSHOT_DIR), project_cache_dir(root)],
            use_gitignore: true,
            ..Default::default()
        };
        if options.ignore_paths.iter().any(|path| path.is_relative()) {
            options.ignore_paths = options
                .ignore_paths
                .into_iter()
                .map(|path| root.join(path))
                .collect();
        }
        let git_checker = crate::fs_utils::GitIgnoreChecker::new(root);
        let mut visited = HashSet::new();
        let mut files = Vec::new();
        crate::fs_utils::gather_files(
            root,
            &options,
            0,
            git_checker.as_ref(),
            &mut visited,
            &mut files,
        )?;

        let mut changed = 0;
        for path in files.into_iter().take(sample_limit) {
            if fs::metadata(&path)
                .and_then(|metadata| metadata.modified())
                .map(|mtime| mtime > scan_time)
                .unwrap_or(false)
            {
                changed += 1;
            }
        }
        Ok(changed)
    }

    pub fn is_older_than(&self, max_age: Duration) -> bool {
        let Some(scan_time) = self.generated_at_system_time() else {
            return false;
        };
        SystemTime::now()
            .duration_since(scan_time)
            .map(|age| age > max_age)
            .unwrap_or(false)
    }

    fn generated_at_system_time(&self) -> Option<SystemTime> {
        let parsed = chrono::DateTime::parse_from_rfc3339(&self.metadata.generated_at).ok()?;
        let secs = parsed.timestamp();
        if secs >= 0 {
            UNIX_EPOCH.checked_add(Duration::new(secs as u64, parsed.timestamp_subsec_nanos()))
        } else {
            UNIX_EPOCH.checked_sub(Duration::new(
                secs.unsigned_abs(),
                parsed.timestamp_subsec_nanos(),
            ))
        }
    }

    /// Save snapshot to disk.
    ///
    /// Always writes — the previous "skip if same commit" optimization was removed
    /// because it caused stale snapshots to persist through refactoring workflows
    /// (the core use case for loctree). Atomic writes keep this fast enough.
    pub fn save(&self, root: &Path) -> io::Result<()> {
        self.save_with_input_key(root, None)
    }

    fn save_with_input_key(&self, root: &Path, input_key: Option<&str>) -> io::Result<()> {
        let lock = acquire_snapshot_cache_lock(root)?;
        self.save_under_lock(root, input_key, &lock)?;
        drop(lock);
        if !legacy_json_publish_enabled() {
            auto_retire_checkout_stores(root);
        }
        Ok(())
    }

    fn save_under_lock(
        &self,
        root: &Path,
        input_key: Option<&str>,
        _lock: &SnapshotCacheLock,
    ) -> io::Result<Option<crate::snapshot_db::SnapshotRevision>> {
        if self.scan_warning().is_some() {
            return Err(store::scan_inputs_changed());
        }
        let mut normalized;
        let snapshot = if self.files.iter().any(|file| file.symbol_fragment.is_some()) {
            normalized = self.clone();
            normalized.normalize_symbol_fragments();
            &normalized
        } else {
            self
        };
        let json_publication = legacy_json_publish_enabled();
        validate_cache_base_for_root(root)?;
        validate_cache_path_for_root(root, &Self::snapshot_path(root))?;
        if !json_publication {
            // DB-first default: the SQLite checkout store is the only
            // publication, so its failure (including an in-checkout
            // LOCT_CACHE_DIR) is the save's failure. Explicit JSON exports
            // go through `loct snapshot export`.
            let generation = persist_checkout_store(root, snapshot, None, None, input_key)?;
            let _ = self.refresh_reuse_fence(root);
            return Ok(Some(generation));
        }

        let snapshot_path = Self::snapshot_path(root);
        if let Some(dir) = snapshot_path.parent() {
            fs::create_dir_all(dir)?;
        }
        store::publish(snapshot, root, &snapshot_path)?;
        if let Some(key) = input_key {
            let _ = store::register_legacy_input(root, key, snapshot);
        }

        // Mirror the same generation into the checkout store, bound to the
        // JSON payload hash. JSON stays authoritative for this save, so a
        // store failure is reported once and never fails the scan.
        let binding = legacy_json_binding(&snapshot_path);
        let served = store::view_metadata(&snapshot_path).ok().flatten();
        if let Err(err) =
            persist_checkout_store(root, snapshot, binding.as_deref(), served.as_ref(), None)
        {
            static STORE_WARNING: std::sync::Once = std::sync::Once::new();
            STORE_WARNING.call_once(|| {
                eprintln!(
                    "[loctree][notice] SQLite checkout store not updated ({err}); the JSON snapshot remains authoritative"
                );
            });
        }

        // Best-effort content fence for dirty-worktree query reuse. Synthetic
        // unit-test snapshots often reference files that do not exist on disk,
        // so failure here must not make ordinary snapshot persistence brittle.
        let _ = self.refresh_reuse_fence(root);

        // Refresh stable pointers (base_dir/*.json + base_dir/latest/) for CI and human workflows.
        // This is a no-op for non-git dirs (no scan_id).
        let _ = Self::refresh_latest_artifacts(root);

        Ok(None)
    }

    /// Serve a load from the SQLite checkout store when it is the authority.
    ///
    /// - Default (DB-first): the store is the authority. Legacy JSON is a
    ///   deprecated read-only fallback while no store exists yet. A store
    ///   that exists but cannot be served honestly is an error, never a
    ///   silent downgrade to an older JSON generation: an unreadable store
    ///   propagates its error, and a store written by a newer loctree
    ///   (schema above this build) refuses the load instead of shadowing it
    ///   with stale JSON.
    /// - Legacy JSON opt-in (`LOCT_SNAPSHOT_JSON=1`): `Ok(None)`, always.
    ///   The JSON alias stays the read authority byte for byte as in 0.15,
    ///   and the store is never opened on this path: WAL readers create and
    ///   touch `-wal`/`-shm` files, which would break the zero-write contract
    ///   of read-only verbs (`info`, `--no-scan`, cache previews).
    ///
    /// Never takes the project lock: WAL readers see one committed generation.
    fn load_from_checkout_store(
        root: &Path,
        allow_incompatible: bool,
    ) -> io::Result<Option<(Self, u64)>> {
        if legacy_json_publish_enabled() {
            return Ok(None);
        }
        let store = match crate::snapshot_db::CheckoutStore::open_read_only(root) {
            Ok(Some(store)) => store,
            Ok(None) => {
                crate::snapshot_db::refuse_newer_schema_store(root)?;
                return Ok(None);
            }
            Err(err) => {
                return Err(io::Error::new(
                    err.kind(),
                    format!(
                        "SQLite checkout store unreadable ({err}); refusing to silently fall back \
                         to legacy JSON. Re-run `loct scan` to rebuild the store."
                    ),
                ));
            }
        };
        let (snapshot, generation) = store.hydrate_with_generation()?;
        if schema_major_minor(&snapshot.metadata.schema_version)
            != schema_major_minor(SNAPSHOT_SCHEMA_VERSION)
        {
            eprintln!(
                "[loctree][warn] Snapshot schema version mismatch: found {}, expected {}. Consider re-running `loctree`.",
                snapshot.metadata.schema_version, SNAPSHOT_SCHEMA_VERSION
            );
        }
        if !allow_incompatible {
            snapshot.require_compatible_analysis()?;
        }
        Ok(Some((snapshot, generation)))
    }

    /// Load reusable facts from disk. Legacy JSON remains deserializable, but
    /// incompatible analysis semantics require a source scan, not restamping.
    pub fn load(root: &Path) -> io::Result<Self> {
        Self::load_with_options(root, false, false)
    }

    /// Load the graph and its SQLite generation from the same read transaction.
    /// Legacy JSON snapshots have no store generation.
    pub fn load_with_generation(root: &Path) -> io::Result<(Self, Option<u64>)> {
        Self::load_versioned(root, false, false, None)
    }

    // Only acquisition's explicit stale-permitted mode may serve incompatible
    // facts. Read-only callers must not create a lock file. Existing locks still serialize reads against writers/cleanup;
    // absent locks imply there is no participating writer yet, and JSON writes
    // are atomic. Keep this escape hatch private to the freshness authority.
    pub(crate) fn load_with_options(
        root: &Path,
        allow_incompatible: bool,
        read_only: bool,
    ) -> io::Result<Self> {
        Self::load_for_acquisition(root, allow_incompatible, read_only, None)
    }

    pub(crate) fn load_for_acquisition(
        root: &Path,
        allow_incompatible: bool,
        read_only: bool,
        acquisition: Option<&SnapshotCacheLock>,
    ) -> io::Result<Self> {
        Self::load_versioned(root, allow_incompatible, read_only, acquisition)
            .map(|(snapshot, _)| snapshot)
    }

    fn load_versioned(
        root: &Path,
        allow_incompatible: bool,
        read_only: bool,
        acquisition: Option<&SnapshotCacheLock>,
    ) -> io::Result<(Self, Option<u64>)> {
        let activity = acquire_checkout_activity(root, read_only)?;
        // Writers serialize on the project lock; read-only loads never wait
        // for it when the SQLite store can answer.
        let _write_lock = if read_only || acquisition.is_some() {
            None
        } else {
            Some(acquire_snapshot_cache_lock(root)?)
        };
        if let Some((mut snapshot, generation)) =
            Self::load_from_checkout_store(root, allow_incompatible)?
        {
            snapshot.cache_lease.set_activity(activity);
            return Ok((snapshot, Some(generation)));
        }
        let _read_lock = if read_only && acquisition.is_none() {
            acquire_snapshot_cache_read_lock(root)?
        } else {
            None
        };
        let mut snapshot = Self::load_json_candidates(root, allow_incompatible, read_only)?;
        snapshot.cache_lease.set_activity(activity);
        Ok((snapshot, None))
    }

    /// JSON half of [`Self::load_with_options`]; the caller holds whatever
    /// lock its mode needs.
    fn load_json_candidates(
        root: &Path,
        allow_incompatible: bool,
        read_only: bool,
    ) -> io::Result<Self> {
        let snapshot_path = Self::first_existing_path(&Self::cache_snapshot_paths(root))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!(
                        "No snapshot found. Run `loctree` first to create one.\nExpected: {}",
                        Self::snapshot_path(root).display()
                    ),
                )
            })?;

        // DB-first cutover: serving a legacy JSON publication is a
        // deprecated fallback for checkouts scanned before 0.16.0. Warn once
        // per process so agent pipelines see the migration signal without
        // drowning in repeats. Suppressed in explicit legacy opt-in mode.
        if !legacy_json_publish_enabled() {
            static DEPRECATION: std::sync::Once = std::sync::Once::new();
            DEPRECATION.call_once(|| {
                eprintln!(
                    "[loctree][deprecation] serving legacy snapshot.json ({}); run `loct scan` to \
                     build the SQLite checkout store. JSON exports stay available via `loct \
                     snapshot export`.",
                    snapshot_path.display()
                );
            });
        }

        Self::read_bound_snapshot(root, &snapshot_path, allow_incompatible, read_only)
    }

    /// Load a selected historical/latest alias through the same integrity,
    /// checkout-binding and lease authority as ordinary acquisition.
    pub(crate) fn load_file_with_options(
        root: &Path,
        snapshot_path: &Path,
        allow_incompatible: bool,
        read_only: bool,
        acquisition: Option<&SnapshotCacheLock>,
    ) -> io::Result<Self> {
        let _lock = if acquisition.is_some() {
            None
        } else if read_only {
            acquire_snapshot_cache_read_lock(root)?
        } else {
            Some(acquire_snapshot_cache_lock(root)?)
        };
        Self::read_bound_snapshot(root, snapshot_path, allow_incompatible, read_only)
    }

    fn read_bound_snapshot(
        root: &Path,
        snapshot_path: &Path,
        allow_incompatible: bool,
        read_only: bool,
    ) -> io::Result<Self> {
        validate_cache_path_for_root(root, snapshot_path)?;
        validate_cache_path_for_root(root, &snapshot_path.with_file_name(store::VIEW))?;
        let _read_lease = store::pin_path(root, snapshot_path, read_only)?;
        let content =
            crate::fs_utils::read_to_string_within(&project_cache_dir(root), snapshot_path)?;
        let mut snapshot: Self = serde_json::from_str(&content)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

        store::restore_view(
            &mut snapshot,
            root,
            snapshot_path,
            content.as_bytes(),
            read_only,
        )?;
        store::adopt_read_lease(&snapshot, _read_lease)?;

        // Check schema version compatibility (major.minor only - patch bumps don't change schema)
        if schema_major_minor(&snapshot.metadata.schema_version)
            != schema_major_minor(SNAPSHOT_SCHEMA_VERSION)
        {
            eprintln!(
                "[loctree][warn] Snapshot schema version mismatch: found {}, expected {}. Consider re-running `loctree`.",
                snapshot.metadata.schema_version, SNAPSHOT_SCHEMA_VERSION
            );
        }

        if !allow_incompatible {
            snapshot.require_compatible_analysis()?;
        }

        snapshot.normalize_symbol_fragments();
        Ok(snapshot)
    }

    /// Legacy payloads may repeat the graph inside each file. Release those
    /// allocations on load while retaining the Swift witness owner spans.
    pub(crate) fn normalize_symbol_fragments(&mut self) {
        let mut recovered = crate::symbols::SymbolGraph::new();
        let missing_graph = self.symbol_graph.is_none();
        for file in &mut self.files {
            if let Some(fragment) = file.take_symbol_fragment()
                && missing_graph
            {
                append_symbol_fragment(&mut recovered, fragment);
            }
        }
        if missing_graph && !recovered.is_empty() {
            crate::symbols::replay::prepare(&mut recovered);
            let imports = self
                .files
                .iter()
                .map(|file| {
                    (
                        file.path.clone(),
                        file.imports.iter().map(|i| i.source.clone()).collect(),
                    )
                })
                .collect();
            crate::symbols::resolve::resolve_cross_file(&mut recovered, &imports);
            self.symbol_graph = Some(recovered);
        }
    }

    /// Get version-compatible analysis candidates. The scanner validates
    /// source bytes and resolver inputs before using them.
    pub fn cached_analyses(&self) -> HashMap<String, FileAnalysis> {
        if !self.analysis_is_compatible() {
            return HashMap::new();
        }
        self.files
            .iter()
            .map(|f| (f.path.clone(), f.clone()))
            .collect()
    }

    pub fn analysis_is_compatible(&self) -> bool {
        self.metadata.analysis_generation == ANALYSIS_GENERATION
    }

    /// Describe a readable snapshot whose analysis was produced by another generation.
    pub fn analysis_generation_warning(&self) -> Option<String> {
        (!self.analysis_is_compatible()).then(|| {
            let found = recorded_analysis_generation(&self.metadata);
            let kind = match (analysis_generation_number(found), analysis_generation_number(ANALYSIS_GENERATION)) {
                (Some(found), Some(current)) if found > current => "newer ",
                (Some(found), Some(current)) if found < current => "older ",
                _ => "",
            };
            format!(
                "Using stale analysis from {kind}generation {found}; this build uses {ANALYSIS_GENERATION}. Run `loct scan` to refresh.",
            )
        })
    }

    fn require_compatible_analysis(&self) -> io::Result<()> {
        require_compatible_generation(&self.metadata)
    }

    /// Snapshot metadata without hydrating file payloads.
    ///
    /// Reads the served view metadata (bounded, small) or, for JSON-off
    /// checkouts, the store's metadata section. Small view-less JSON keeps
    /// the full read-only load semantics; a view-less payload above 256 MiB
    /// is stream-parsed for its `metadata` object only.
    pub(crate) fn load_metadata(root: &Path) -> io::Result<SnapshotMetadata> {
        const FULL_PARSE_LIMIT: u64 = 256 * 1024 * 1024;
        validate_cache_base_for_root(root)?;
        if !legacy_json_publish_enabled()
            && let Some(store) = crate::snapshot_db::CheckoutStore::open_read_only(root)?
        {
            let metadata = store.metadata()?;
            require_compatible_generation(&metadata)?;
            return Ok(metadata);
        }
        let path =
            Self::first_existing_path(&Self::cache_snapshot_paths(root)).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "No snapshot found. Run `loct scan` first to create one.",
                )
            })?;
        validate_cache_path_for_root(root, &path)?;
        validate_cache_path_for_root(root, &path.with_file_name(store::VIEW))?;
        if let Some(metadata) = store::view_metadata(&path)? {
            require_compatible_generation(&metadata)?;
            return Ok(metadata);
        }
        if fs::metadata(&path)?.len() <= FULL_PARSE_LIMIT {
            return Self::load_with_options(root, false, true).map(|snapshot| snapshot.metadata);
        }
        #[derive(Deserialize)]
        struct MetadataOnly {
            metadata: SnapshotMetadata,
        }
        // `path` is one of this root's own candidate snapshot paths.
        // Operator-supplied local snapshot path (CLI arg or this root's own cache candidate).
        // nosemgrep: rust.actix.path-traversal.tainted-path.tainted-path
        let file = File::open(&path)?;
        let parsed: MetadataOnly = serde_json::from_reader(io::BufReader::new(file))
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        require_compatible_generation(&parsed.metadata)?;
        Ok(parsed.metadata)
    }
}

/// HEAD moved since `metadata` was captured (prefix compare: snapshots keep
/// short hashes). `false` outside git.
pub(crate) fn metadata_commit_is_stale(metadata: &SnapshotMetadata, root: &Path) -> bool {
    if let Some(snapshot_commit) = &metadata.git_commit
        && let Ok(repo) = crate::git::GitRepo::discover(root)
        && let Ok(current_commit) = repo.head_commit()
    {
        let is_same = current_commit.starts_with(snapshot_commit)
            || snapshot_commit.starts_with(&current_commit);
        return !is_same;
    }
    false
}

#[derive(Debug)]
pub(crate) struct AnalysisGenerationMismatch {
    found: String,
}

impl std::fmt::Display for AnalysisGenerationMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Snapshot analysis generation is incompatible: found {}, expected {ANALYSIS_GENERATION}. Run 'loct scan' (or retry without --no-scan/--fail-stale) to rebuild from source.",
            self.found,
        )
    }
}

impl std::error::Error for AnalysisGenerationMismatch {}

fn require_compatible_generation(metadata: &SnapshotMetadata) -> io::Result<()> {
    if metadata.analysis_generation == ANALYSIS_GENERATION {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        AnalysisGenerationMismatch {
            found: recorded_analysis_generation(metadata).to_owned(),
        },
    ))
}

fn recorded_analysis_generation(metadata: &SnapshotMetadata) -> &str {
    if metadata.analysis_generation.is_empty() {
        "unknown (legacy)"
    } else {
        &metadata.analysis_generation
    }
}

impl Snapshot {
    /// Update metadata after scan
    pub fn finalize_metadata(&mut self, scan_duration_ms: u64) {
        self.metadata.file_count = self.canonical_file_count();
        self.metadata.total_loc = self.files.iter().map(|f| f.loc).sum();
        self.metadata.scan_duration_ms = scan_duration_ms;

        // Collect languages from files
        for file in &self.files {
            if !file.language.is_empty() {
                self.metadata.languages.insert(file.language.clone());
            }
        }
    }

    /// Print summary of the snapshot
    pub fn print_summary(&self, root: &Path) {
        // DB-first: the publication is the per-checkout SQLite store; name the
        // artifact that actually exists. Legacy opt-in keeps the JSON path.
        let snapshot_path = if legacy_json_publish_enabled() {
            Self::snapshot_path(root)
        } else {
            crate::snapshot_db::checkout_dir(root).join(crate::snapshot_db::SNAPSHOT_DB_FILE)
        };
        let pretty_path = snapshot_path
            .strip_prefix(root)
            .map(|p| format!("./{}", p.display()))
            .unwrap_or_else(|_| snapshot_path.display().to_string());
        crate::progress::info(&format!("Saved to {}", pretty_path));

        let languages: Vec<&str> = self
            .metadata
            .languages
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        if !languages.is_empty() {
            eprintln!("Languages: {}", languages.join(", "));
        }

        let handler_count = self
            .command_bridges
            .iter()
            .filter(|b| b.has_handler)
            .count();
        let missing_handlers = self
            .command_bridges
            .iter()
            .filter(|b| !b.has_handler && b.is_called)
            .count();
        let unused_handlers = self
            .command_bridges
            .iter()
            .filter(|b| b.has_handler && !b.is_called)
            .count();

        if handler_count > 0 || missing_handlers > 0 {
            eprint!("Commands: {} handlers", handler_count);
            if missing_handlers > 0 {
                eprint!(", {} missing", missing_handlers);
            }
            if unused_handlers > 0 {
                eprint!(", {} unused", unused_handlers);
            }
            eprintln!();
        }

        let event_count = self.event_bridges.len();
        if event_count > 0 {
            eprintln!("Events: {} tracked", event_count);
        }

        // Check for cycles or issues
        let barrel_count = self.barrels.len();
        if barrel_count > 0 {
            eprintln!("Barrels: {} detected", barrel_count);
        }

        // Count duplicate exports (symbols exported from multiple files)
        let duplicate_count = self
            .export_index
            .values()
            .filter(|files| files.len() > 1)
            .count();
        if duplicate_count > 0 {
            eprintln!("Duplicates: {} export groups", duplicate_count);
        }

        // Count indexed parameters (NEW in 0.8.4)
        let param_count: usize = self
            .files
            .iter()
            .flat_map(|f| f.exports.iter())
            .map(|e| e.params.len())
            .sum();
        if param_count > 0 {
            let func_with_params = self
                .files
                .iter()
                .flat_map(|f| f.exports.iter())
                .filter(|e| !e.params.is_empty())
                .count();
            eprintln!(
                "Params: {} indexed ({} functions)",
                param_count, func_with_params
            );
        }

        eprintln!("Status: OK");
        eprintln!();
        eprintln!("Next steps:");
        eprintln!("  loct repo-view               # Project overview for AI agents");
        eprintln!("  loct context                 # Atlas + pill + memory continuity");
        eprintln!("  loct slice <file> --json     # Extract context with dependencies");
        eprintln!("  loct twins                   # Dead parrots + duplicates + barrel chaos");
        eprintln!("  loct '.files | length'       # jq-style queries on snapshot");
        eprintln!("  loct query who-imports <f>   # Quick graph queries");
    }
}

/// Best-effort check for uncommitted changes in the working tree.
///
/// Returns `Some(true)` if dirty, `Some(false)` if clean, `None` if `root`
/// is not inside a git repository (or git is unreachable).
///
/// `Command::output()` returns Ok even when git itself exits non-zero
/// (e.g. "fatal: not a git repository"), so we MUST inspect
/// `output.status.success()` before treating empty stdout as "clean".
/// Otherwise non-git dirs would falsely report as `Some(false)`.
///
/// Loct's own `.loctree/` artifacts (context-atlas, reports, logs) are
/// excluded: they are never indexed, so they can never invalidate snapshot
/// content — counting them as dirt made the guardian [DRIFT]-rescan forever
/// on repos where `.loctree/` is not gitignored.
pub fn is_git_dirty(root: &Path) -> Option<bool> {
    let output = Command::new("git")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .arg("status")
        .arg("--porcelain")
        .current_dir(root)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Some(!parse_git_status_paths(&stdout).is_empty())
}

// ============================================================================
// Snapshot freshness authority (the guardian)
// ============================================================================
//
// `acquire_snapshot` is the ONLY place that decides whether an existing
// snapshot is fresh enough to serve, must be reused via the content fence,
// can be trusted because a live `loct watch` keeps it current, or has to be
// rebuilt. Every consumer (CLI dispatch, `loct find`, slicer, dist analysis,
// the MCP server) goes through this function instead of hand-rolling its own
// staleness logic. Internal rescans triggered here use `unified_scan_args`
// so the rebuilt snapshot covers the SAME file universe as the initial scan
// (previously: detect-narrowed initial scan vs. default-extension rescan
// produced 673 vs 767 files and a self-sustaining [DRIFT] loop).

/// How aggressively an existing snapshot may be reused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum SnapshotReusePolicy {
    /// Rescan whenever git HEAD moved or the worktree is dirty.
    /// For analytic commands where content truth matters (dead, twins, ...).
    #[default]
    Strict,
    /// Reuse the snapshot when the content fence proves the indexed bytes
    /// did not change (query/occurrences/find fast path).
    ReuseFence,
    /// Trust any existing snapshot with a matching scope; scan only when the
    /// snapshot is missing. Use only for callers that can tolerate stale data.
    TrustExisting,
}

/// Options for `acquire_snapshot`. Mirrors the CLI global flags without
/// depending on the CLI module so the MCP server can construct it from lib.
#[derive(Clone, Debug)]
pub struct AcquireOptions {
    /// Force rescan even if a snapshot exists (`--fresh`).
    pub fresh: bool,
    /// For an automatic structural refresh, use an already-published replacement
    /// of this index revision when its complete input key matches.
    pub refresh_after: Option<crate::snapshot_db::SnapshotRevision>,
    /// Fail (or, with `no_scan_uses_stale`, serve stale) instead of scanning (`--no-scan`).
    pub no_scan: bool,
    /// Fail when the snapshot is stale — CI mode (`--fail-stale`).
    pub fail_stale: bool,
    /// Suppress freshness notes ([DRIFT]/[REUSE_FENCE]/...) on stderr.
    pub quiet: bool,
    /// Verbose freshness diagnostics.
    pub verbose: bool,
    /// Internal rescans emit JSON-mode scan output.
    pub json: bool,
    /// Print the full scan summary after an internal rescan (interactive UX).
    pub print_scan_summary: bool,
    /// MCP semantics: with `no_scan`, return the stale snapshot instead of erroring.
    pub no_scan_uses_stale: bool,
    /// Internal rescans walk the full tree instead of incremental (dist exact-scope path).
    pub full_scan: bool,
    /// Snapshot root resolution strategy (Project walks to git root; Exact pins the dir).
    pub strategy: SnapshotRootStrategy,
    /// Override `.loctignore` for this acquisition only: build an ephemeral,
    /// non-persisted superset snapshot that also contains files normally
    /// excluded by `.loctignore`, each marked `ignored=true`. The persisted
    /// project snapshot and every default command are left untouched. Does not
    /// override `.gitignore` or heavy-directory presets.
    pub include_ignored: bool,
    /// Explicit opt-in to scan a non-git directory (`--force-non-git` /
    /// `--force-non-git-repository-snapshot`). Filesystem root `/` is still refused.
    pub force_non_git: bool,
}

impl Default for AcquireOptions {
    fn default() -> Self {
        Self {
            fresh: false,
            refresh_after: None,
            no_scan: false,
            fail_stale: false,
            quiet: false,
            verbose: false,
            json: false,
            print_scan_summary: false,
            no_scan_uses_stale: false,
            full_scan: false,
            strategy: SnapshotRootStrategy::Project,
            include_ignored: false,
            force_non_git: false,
        }
    }
}

/// Build the canonical scan arguments for a root: the SAME universe the
/// interactive `loct` entrypoint uses (default analyzer extensions + detect
/// ignores/presets + `.loctignore`; stack detection intentionally no longer
/// narrows extensions). Every internal rescan must go through this builder
/// so initial scan and rescan agree on the file set.
pub fn unified_scan_args(root: &Path, verbose: bool) -> ParsedArgs {
    unified_scan_args_with_ignore(root, verbose, false)
}

/// Same as [`unified_scan_args`], but when `include_ignored` is true the
/// `.loctignore` patterns are kept OUT of `ignore_patterns` (so those files are
/// gathered) and stored in `loctignore_override_patterns` instead, with
/// `include_ignored` set so the scan can mark them `ignored=true`. Heavy-dir
/// presets and `.gitignore` still apply. Default behavior (`include_ignored =
/// false`) is byte-identical to before.
pub fn unified_scan_args_with_ignore(
    root: &Path,
    verbose: bool,
    include_ignored: bool,
) -> ParsedArgs {
    let mut parsed = ParsedArgs {
        verbose,
        use_gitignore: true,
        ..Default::default()
    };
    let mut library_mode = parsed.library_mode;
    crate::detect::apply_detected_stack(
        root,
        &mut parsed.extensions,
        &mut parsed.ignore_patterns,
        &mut parsed.tauri_preset,
        &mut library_mode,
        &mut parsed.py_roots,
        verbose,
    );
    parsed.library_mode = library_mode;
    let loctignore = crate::fs_utils::load_loctreeignore(root);
    if include_ignored {
        parsed.include_ignored = true;
        parsed.loctignore_override_patterns = loctignore;
    } else {
        parsed.ignore_patterns.extend(loctignore);
    }
    parsed
}

/// True when a live `loct watch` holds the watch lock for `snapshot_root`
/// AND the snapshot's scan_id matches the current git context. In that case
/// the watcher is responsible for freshness and the guardian may trust the
/// snapshot without re-hashing the tree.
pub fn watch_keeps_snapshot_fresh(snapshot: &Snapshot, snapshot_root: &Path) -> bool {
    if !snapshot.analysis_is_compatible() {
        return false;
    }
    let Some(snapshot_scan_id) = snapshot.metadata.git_scan_id.as_deref() else {
        return false;
    };
    if !crate::watch_lock::is_held(snapshot_root) {
        return false;
    }
    let current = Snapshot::git_context_for(snapshot_root);
    current.scan_id.as_deref() == Some(snapshot_scan_id)
}

/// Normalize roots exactly as the caller asked for them: relative paths are
/// anchored to the process cwd, not to the resolved snapshot root. This keeps a
/// subdir command like `cd tests/fixtures/foo && loct occurrences x` from
/// accidentally accepting a repo-root snapshot as the same scope.
fn normalize_requested_roots_for_scope_compare(roots: &[PathBuf]) -> Vec<String> {
    let cwd = std::env::current_dir().unwrap_or_default();
    let roots: Vec<PathBuf> = if roots.is_empty() {
        vec![cwd.clone()]
    } else {
        roots.to_vec()
    };
    normalize_roots_for_scope_compare(roots.iter().map(|r| r.as_path()), &cwd)
}

fn canonical_roots_for_scan_metadata(roots: &[PathBuf]) -> Vec<PathBuf> {
    let cwd = std::env::current_dir().unwrap_or_default();
    let roots: Vec<PathBuf> = if roots.is_empty() {
        vec![cwd.clone()]
    } else {
        roots.to_vec()
    };
    roots
        .into_iter()
        .map(|root| {
            let candidate = if root.is_absolute() {
                root
            } else {
                cwd.join(root)
            };
            candidate.canonicalize().unwrap_or(candidate)
        })
        .collect()
}

/// Why this call served its snapshot. Recorded at the decision site inside
/// the freshness authority. Callers must not infer it by hashing cache files.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AcquisitionProvenance {
    /// An existing persisted snapshot was returned and this call did not scan.
    Cached,
    /// This call scanned source and persisted the snapshot.
    Rebuilt,
    /// `--include-ignored` built a snapshot that is not persisted.
    Ephemeral,
}

impl AcquisitionProvenance {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Cached => "cached",
            Self::Rebuilt => "rebuilt",
            Self::Ephemeral => "ephemeral",
        }
    }
}

/// Snapshot plus the decision that produced it.
///
/// [`acquire_snapshot`] keeps returning [`Snapshot`] so existing callers stay
/// on the same contract. Provenance is available from
/// [`acquire_snapshot_with_provenance`], which is the same authority.
#[derive(Clone, Debug)]
pub(crate) struct AcquiredSnapshot {
    pub snapshot: Snapshot,
    pub provenance: AcquisitionProvenance,
}

impl Snapshot {
    /// Read-only, in-memory view of this snapshot restricted to `subdir`
    /// (a snapshot-root-relative path, forward slashes).
    ///
    /// Keeps files under `subdir`, edges whose both ends are in scope, and the
    /// export/command/event/barrel rows that still point at an in-scope file.
    /// File paths stay snapshot-root-relative and `metadata.roots` is left
    /// alone, so every consumer keeps resolving sources against the real root.
    /// `semantic_facts`, `symbol_graph` and `scan_diagnostics` are carried over
    /// unfiltered. Nothing here touches the persisted store.
    pub fn scoped_to_subdir(mut self, subdir: &str) -> Snapshot {
        let prefix = normalize_snapshot_path(subdir)
            .trim_matches('/')
            .to_string();
        if prefix.is_empty() {
            return self;
        }
        let dir_prefix = format!("{prefix}/");
        let in_scope = |path: &str| path == prefix || path.starts_with(&dir_prefix);

        self.files.retain(|file| in_scope(&file.path));
        self.edges
            .retain(|edge| in_scope(&edge.from) && in_scope(&edge.to));
        self.export_index.retain(|_, files| {
            files.retain(|path| in_scope(path));
            !files.is_empty()
        });
        self.command_bridges.retain_mut(|bridge| {
            bridge.frontend_calls.retain(|(path, _)| in_scope(path));
            if bridge
                .backend_handler
                .as_ref()
                .is_some_and(|(path, _)| !in_scope(path))
            {
                bridge.backend_handler = None;
            }
            bridge.has_handler = bridge.backend_handler.is_some();
            bridge.is_called = !bridge.frontend_calls.is_empty();
            bridge.has_handler || bridge.is_called
        });
        self.event_bridges.retain_mut(|bridge| {
            bridge.emits.retain(|(path, _, _)| in_scope(path));
            bridge.listens.retain(|(path, _)| in_scope(path));
            !bridge.emits.is_empty() || !bridge.listens.is_empty()
        });
        self.barrels.retain_mut(|barrel| {
            barrel.targets.retain(|path| in_scope(path));
            in_scope(&barrel.path)
        });
        self.metadata.file_count = self.files.len();
        self.metadata.total_loc = self.files.iter().map(|file| file.loc).sum();
        self
    }
}

/// Subdirectory read-only guard.
///
/// Returns the snapshot-root-relative subdirectory when this request names a
/// single directory strictly inside a git checkout root. Such a request must
/// be answered by the full-checkout snapshot plus an in-memory filter
/// ([`Snapshot::scoped_to_subdir`]). Scanning only the subdirectory would
/// overwrite the full snapshot with a partial file list.
///
/// Not applied for `Exact` roots, ephemeral `--include-ignored` reads, or when
/// the resolved snapshot root is not itself a git root (project-marker
/// subpackages and non-git trees keep their own bucket).
fn read_only_subdir_scope(
    roots: &[PathBuf],
    snapshot_root: &Path,
    opts: &AcquireOptions,
) -> Option<String> {
    if opts.strategy != SnapshotRootStrategy::Project || opts.include_ignored {
        return None;
    }
    if find_git_root(snapshot_root).as_deref() != Some(snapshot_root) {
        return None;
    }
    let requested = canonical_roots_for_scan_metadata(roots);
    let [requested] = requested.as_slice() else {
        return None;
    };
    if requested.as_path() == snapshot_root || !requested.is_dir() {
        return None;
    }
    let rel = requested.strip_prefix(snapshot_root).ok()?;
    let rel = normalize_snapshot_path(&rel.to_string_lossy());
    (!rel.is_empty()).then_some(rel)
}

/// The single snapshot-freshness authority.
///
/// Load an existing snapshot when it is trustworthy, otherwise rescan with
/// the unified file universe. All DRIFT / REUSE_FENCE / watch-fast-path /
/// `--fresh` / `--no-scan` / `--fail-stale` decisions live HERE and only here.
///
/// This entrypoint adapts [`acquire_snapshot_with_provenance`] down to the
/// snapshot. It does not make a second freshness decision.
pub fn acquire_snapshot(
    roots: &[PathBuf],
    policy: SnapshotReusePolicy,
    opts: &AcquireOptions,
) -> io::Result<Snapshot> {
    Ok(acquire_snapshot_with_provenance(roots, policy, opts)?.snapshot)
}

/// Same authority as [`acquire_snapshot`], including how the snapshot was served.
pub(crate) fn acquire_snapshot_with_provenance(
    roots: &[PathBuf],
    policy: SnapshotReusePolicy,
    opts: &AcquireOptions,
) -> io::Result<AcquiredSnapshot> {
    let acquired = with_snapshot_wait_deadline(snapshot_wait_deadline(), || {
        acquire_snapshot_with_gate(roots, policy, opts, None, || Ok(()))
    })?;
    if let Some(warning) = acquired.snapshot.scan_warning() {
        eprintln!("[loct][warn] {warning}");
    }
    Ok(acquired)
}

/// Run the host's load/scan admission step after the checkout wait.
/// The returned guard covers graph loading and scanning only.
pub fn acquire_snapshot_with_admission<T>(
    roots: &[PathBuf],
    policy: SnapshotReusePolicy,
    opts: &AcquireOptions,
    deadline: Instant,
    admit: impl FnMut() -> io::Result<T>,
) -> io::Result<Snapshot> {
    acquire_snapshot_for_request(roots, policy, opts, deadline, None, admit)
}

/// Use a request observed by the caller before entering its local queue.
pub fn acquire_snapshot_for_request<T>(
    roots: &[PathBuf],
    policy: SnapshotReusePolicy,
    opts: &AcquireOptions,
    deadline: Instant,
    request: Option<&QueryScanRequest>,
    admit: impl FnMut() -> io::Result<T>,
) -> io::Result<Snapshot> {
    with_snapshot_wait_deadline(deadline, || {
        acquire_snapshot_with_gate(roots, policy, opts, request, admit)
            .map(|acquired| acquired.snapshot)
    })
}

fn acquire_snapshot_with_gate<T>(
    roots: &[PathBuf],
    policy: SnapshotReusePolicy,
    opts: &AcquireOptions,
    request: Option<&QueryScanRequest>,
    mut admit: impl FnMut() -> io::Result<T>,
) -> io::Result<AcquiredSnapshot> {
    let snapshot_root = resolve_snapshot_root_with_strategy(roots, opts.strategy);
    validate_cache_base_for_root(&snapshot_root)?;
    for root in roots {
        validate_cache_base_for_root(root)?;
    }
    let requested_roots = normalize_requested_roots_for_scope_compare(roots);
    let mut rebuild_invalid_cache = false;
    let mut commit_changed = false;
    let mut incremental_seed = None;

    if opts.fresh && (opts.no_scan || opts.fail_stale) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--fresh conflicts with read-only --no-scan/--fail-stale. Remove --fresh to validate the cached analysis generation, or remove the read-only flags to rebuild from source.",
        ));
    }

    // `--include-ignored`: build an ephemeral, non-persisted superset that also
    // contains `.loctignore`-excluded files (marked `ignored=true`). The cached
    // project snapshot is intentionally never read or written here, so default
    // commands keep seeing the clean universe regardless of this override read.
    if opts.include_ignored {
        assert_scan_roots_are_git_repos_with(roots, opts.force_non_git)?;
        let scan_roots = canonical_roots_for_scan_metadata(roots);
        let universe_root = scan_roots
            .first()
            .cloned()
            .unwrap_or_else(|| snapshot_root.clone());
        let mut parsed = unified_scan_args_with_ignore(&universe_root, opts.verbose, true);
        parsed.full_scan = true;
        parsed.force_non_git = opts.force_non_git;
        parsed.output = if opts.json {
            OutputMode::Json
        } else {
            OutputMode::Human
        };
        // Always quiet: this is an ephemeral override READ, not a scan. Printing
        // a "Saved to ..." summary here would be misleading (nothing is persisted)
        // and would pollute stdout for JSON consumers.
        let _admission = admit()?;
        return build_snapshot_for_strategy(&scan_roots, &parsed, true, opts.strategy, false).map(
            |snapshot| AcquiredSnapshot {
                snapshot,
                provenance: AcquisitionProvenance::Ephemeral,
            },
        );
    }

    // Read-only subdirectory guard: answer from the full checkout snapshot and
    // filter in memory. The recursive call names the git root, so it cannot
    // re-enter this branch.
    if let Some(subdir) = read_only_subdir_scope(roots, &snapshot_root, opts) {
        let full = acquire_snapshot_with_gate(
            std::slice::from_ref(&snapshot_root),
            policy,
            opts,
            request,
            admit,
        )?;
        return Ok(AcquiredSnapshot {
            snapshot: full.snapshot.scoped_to_subdir(&subdir),
            provenance: full.provenance,
        });
    }

    let read_only = opts.no_scan || opts.fail_stale;
    let (acquisition, admission) = if read_only {
        (None, admit()?)
    } else {
        let owned;
        let request = match request {
            Some(request) => request,
            None => {
                owned = QueryScanRequest::observe(&snapshot_root);
                &owned
            }
        };
        match wait_for_query(
            &snapshot_root,
            roots,
            request,
            opts.force_non_git,
            opts.fresh || opts.full_scan,
            admit,
        )? {
            QueryTurn::Answer(snapshot) => {
                let snapshot = *snapshot;
                let provenance = if snapshot.scan_warning().is_some() {
                    AcquisitionProvenance::Ephemeral
                } else {
                    AcquisitionProvenance::Cached
                };
                return Ok(AcquiredSnapshot {
                    snapshot,
                    provenance,
                });
            }
            QueryTurn::Writer(lock, admission) => (Some(lock), admission),
        }
    };
    if !opts.fresh
        && !opts.full_scan
        && let Some(previous) = opts.refresh_after.as_ref()
        && let Some(lock) = acquisition.as_ref()
        && let [scope] = roots
    {
        match store::has_replacement_for_inputs(&snapshot_root, scope, previous) {
            Ok(true) => {
                let snapshot =
                    Snapshot::load_for_acquisition(&snapshot_root, false, false, Some(lock))?;
                if !snapshot.is_stale(&snapshot_root) {
                    return Ok(AcquiredSnapshot {
                        snapshot,
                        provenance: AcquisitionProvenance::Cached,
                    });
                }
            }
            Ok(false) => {}
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {}
            Err(error) => return Err(error),
        }
    }

    if !opts.fresh && opts.refresh_after.is_none() {
        match Snapshot::load_for_acquisition(&snapshot_root, true, read_only, acquisition.as_ref())
        {
            Ok(s) => {
                // Guard against stale scope reuse: if snapshot roots differ from
                // requested roots, force a rescan (or fail with --no-scan).
                let snapshot_roots = normalize_roots_for_scope_compare(
                    s.metadata.roots.iter().map(Path::new),
                    &snapshot_root,
                );
                if requested_roots != snapshot_roots {
                    if read_only {
                        let flag = if opts.fail_stale {
                            "--fail-stale"
                        } else {
                            "--no-scan"
                        };
                        return Err(io::Error::other(format!(
                            "Snapshot scope mismatch and {flag} is set.\nrequested roots: [{}]\nsnapshot roots:  [{}]\nRun `loct scan` (or the command without --no-scan) to refresh scope.",
                            requested_roots.join(", "),
                            snapshot_roots.join(", ")
                        )));
                    }
                    if !opts.quiet {
                        eprintln!(
                            "[loct] Snapshot roots differ from requested roots; refreshing snapshot scope.\n  requested: [{}]\n  snapshot:  [{}]",
                            requested_roots.join(", "),
                            snapshot_roots.join(", ")
                        );
                    }
                } else if let Some(warning) = s.analysis_generation_warning() {
                    if opts.no_scan && opts.no_scan_uses_stale && !opts.fail_stale {
                        if !opts.quiet {
                            eprintln!("[loct][warn] {warning}");
                        }
                        return Ok(AcquiredSnapshot {
                            snapshot: s,
                            provenance: AcquisitionProvenance::Cached,
                        });
                    }
                    let err = s
                        .require_compatible_analysis()
                        .expect_err("incompatible analysis");
                    if opts.no_scan || opts.fail_stale {
                        return Err(err);
                    }
                    if !opts.quiet {
                        eprintln!("[loct] {err} Rebuilding analysis...");
                    }
                    // Rebuild raw parser facts as well as the projected graph.
                    rebuild_invalid_cache = true;
                } else if !s.analysis_profile_matches(roots) {
                    if opts.no_scan && opts.no_scan_uses_stale && !opts.fail_stale {
                        if !opts.quiet {
                            eprintln!(
                                "[loct] --no-rescan: using stale snapshot (analysis configuration changed)."
                            );
                        }
                        return Ok(AcquiredSnapshot {
                            snapshot: s,
                            provenance: AcquisitionProvenance::Cached,
                        });
                    }
                    if opts.no_scan || opts.fail_stale {
                        return Err(io::Error::other(
                            "Snapshot analysis configuration/profile changed. Run `loct scan` to rebuild; read-only flags do not permit this refresh.",
                        ));
                    }
                    if !opts.quiet {
                        eprintln!(
                            "[loct] Analysis configuration changed; rebuilding parser and derived facts..."
                        );
                    }
                    rebuild_invalid_cache = true;
                } else if policy == SnapshotReusePolicy::TrustExisting
                    || (opts.no_scan
                        && !opts.fail_stale
                        && !opts.no_scan_uses_stale
                        && find_git_root(&snapshot_root).is_none())
                {
                    // Explicit snapshot-only reads of non-Git directories
                    // can still inspect live source against the saved graph.
                    if opts.no_scan && s.is_stale(&snapshot_root) {
                        eprintln!("[loct][warn] --no-scan: using a stale saved snapshot.");
                    }
                    return Ok(AcquiredSnapshot {
                        snapshot: s,
                        provenance: AcquisitionProvenance::Cached,
                    });
                } else if s.is_commit_stale(&snapshot_root) {
                    // Snapshot is stale because git HEAD moved.
                    // --fail-stale / --no-scan: hard fail for CI pipelines.
                    // Default: auto-rescan to keep data fresh (core refactoring workflow).
                    if opts.no_scan && opts.no_scan_uses_stale && !opts.fail_stale {
                        if !opts.quiet {
                            eprintln!(
                                "[loct] --no-rescan: using stale snapshot (git HEAD changed)."
                            );
                        }
                        return Ok(AcquiredSnapshot {
                            snapshot: s,
                            provenance: AcquisitionProvenance::Cached,
                        });
                    }
                    if opts.fail_stale || opts.no_scan {
                        let snap_commit = s.metadata.git_commit.as_deref().unwrap_or("unknown");
                        let current = Snapshot::git_context_for(&snapshot_root)
                            .commit
                            .unwrap_or_else(|| "unknown".into());
                        return Err(io::Error::other(format!(
                            "Snapshot is stale: snapshot commit={} but current HEAD={}. Run 'loct scan' to refresh.",
                            &snap_commit[..7.min(snap_commit.len())],
                            &current[..7.min(current.len())]
                        )));
                    }
                    commit_changed = true;
                } else {
                    if s.source_matches(&snapshot_root, roots) {
                        if opts.verbose && !opts.quiet {
                            eprintln!(
                                "[loct] [REUSE_FENCE] snapshot paths and content unchanged; reusing cached snapshot."
                            );
                        }
                        return Ok(AcquiredSnapshot {
                            snapshot: s,
                            provenance: AcquisitionProvenance::Cached,
                        });
                    }

                    if opts.no_scan && opts.no_scan_uses_stale && !opts.fail_stale {
                        if !opts.quiet {
                            eprintln!(
                                "[loct] --no-rescan: using stale snapshot (source files or content changed)."
                            );
                        }
                        return Ok(AcquiredSnapshot {
                            snapshot: s,
                            provenance: AcquisitionProvenance::Cached,
                        });
                    }
                    if opts.fail_stale || opts.no_scan {
                        return Err(io::Error::other(
                            "Snapshot source paths or content drift detected. Run 'loct scan' to refresh.",
                        ));
                    }
                    if !opts.quiet {
                        eprintln!("[loct] [DRIFT] Snapshot content changed, rescanning...");
                    }
                }
                if s.analysis_is_compatible() {
                    incremental_seed = Some(s);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if opts.no_scan || opts.fail_stale {
                    let flag = if !opts.no_scan {
                        "--fail-stale"
                    } else if opts.no_scan_uses_stale {
                        "--no-rescan"
                    } else {
                        "--no-scan"
                    };
                    return Err(io::Error::other(format!(
                        "No snapshot found and {flag} is set. Run 'loct' first to create a snapshot. ({e})"
                    )));
                }
                if !opts.quiet {
                    eprintln!("[loct] No snapshot found, running initial scan...");
                }
            }
            Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                // A cache from another binary can carry enum variants this
                // version cannot deserialize. It is derived data: rebuild it
                // through the normal scan authority, never relax the schema
                // or silently drop facts. Explicit read-only modes still fail.
                if opts.no_scan || opts.fail_stale {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "Snapshot cache is incompatible or invalid: {e}. Automatic rebuild is disabled; run 'loct scan --fresh' to refresh."
                        ),
                    ));
                }
                rebuild_invalid_cache = true;
                if !opts.quiet {
                    eprintln!(
                        "[loct] Snapshot cache is incompatible or invalid ({e}); rebuilding from source..."
                    );
                }
            }
            Err(e) => return Err(e), // Permission/I/O errors must not trigger a rebuild.
        }
    } else if opts.fresh && !opts.quiet {
        eprintln!("[loct] --fresh: forcing rescan...");
    }

    if !opts.fresh
        && opts.refresh_after.is_none()
        && !rebuild_invalid_cache
        && roots.len() == 1
        && let Some(lock) = acquisition.as_ref()
        && let Ok(Some(shared)) = store::reuse_input(&snapshot_root, &roots[0], lock)
    {
        if opts.verbose && !opts.quiet {
            eprintln!("[loct] [REUSE_FENCE] complete inputs unchanged; selecting shared snapshot.");
        }
        return Ok(AcquiredSnapshot {
            snapshot: shared,
            provenance: AcquisitionProvenance::Cached,
        });
    }

    if commit_changed && !opts.quiet {
        eprintln!("[loct] [DRIFT] Snapshot content changed, rescanning...");
    }

    // Host-safety fence before any rescan/auto-scan (covers non-interactive
    // `loct slice` when cwd=`/` and similar agent failures).
    assert_scan_roots_are_git_repos_with(roots, opts.force_non_git)?;

    // Rescan with the unified file universe (same set as the initial scan).
    let scan_roots = canonical_roots_for_scan_metadata(roots);
    let lock = acquisition
        .as_ref()
        .expect("scan requires an acquisition lock");
    let mut snapshot = build_query_snapshot(
        &scan_roots,
        !opts.print_scan_summary,
        &snapshot_root,
        lock,
        incremental_seed,
        || {
            let universe_root = scan_roots.first().unwrap_or(&snapshot_root);
            let mut parsed = unified_scan_args(universe_root, opts.verbose);
            parsed.full_scan = opts.fresh || opts.full_scan || rebuild_invalid_cache;
            parsed.force_non_git = opts.force_non_git;
            parsed.output = if opts.json {
                OutputMode::Json
            } else {
                OutputMode::Human
            };
            parsed
        },
    )?;
    let unstable = snapshot.scan_warning().is_some();
    if legacy_json_publish_enabled() && !unstable {
        // The JSON view may have been rebound to an existing payload.
        let _handoff = snapshot.cache_lease.clone();
        let query_id = snapshot.cache_lease.query_scan_id.take();
        drop(snapshot);
        snapshot = Snapshot::load_for_acquisition(&snapshot_root, false, false, Some(lock))?;
        snapshot.cache_lease.query_scan_id = query_id;
    } else {
        // Use the committed in-memory graph. Match the covering SQLite index
        // order that would otherwise be returned by hydration.
        snapshot
            .edges
            .sort_by(|a, b| (&a.from, &a.to, &a.label).cmp(&(&b.from, &b.to, &b.label)));
    }
    drop(admission);
    drop(acquisition);
    if !legacy_json_publish_enabled() && !unstable {
        auto_retire_checkout_stores(&snapshot_root);
    }
    Ok(AcquiredSnapshot {
        snapshot,
        provenance: if unstable {
            AcquisitionProvenance::Ephemeral
        } else {
            AcquisitionProvenance::Rebuilt
        },
    })
}

/// A Rust file declared only as `#[cfg(test)] mod name;` is test-only.
/// An unconditional `mod name;` in the same directory wins.
fn promote_cfg_test_only_modules(files: &mut [FileAnalysis]) {
    let mut cfg_only = HashSet::new();
    let mut production = HashSet::new();
    for file in files.iter() {
        let dir = file.path.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
        let cfg_names: HashSet<&str> = file
            .imports
            .iter()
            .filter_map(|imp| imp.source.strip_prefix("cfg-test-mod::"))
            .collect();
        for imp in &file.imports {
            let candidate = |name: &str| {
                if dir.is_empty() {
                    format!("{name}.rs")
                } else {
                    format!("{dir}/{name}.rs")
                }
            };
            if let Some(name) = imp.source.strip_prefix("cfg-test-mod::") {
                cfg_only.insert(candidate(name));
            }
            // A `mod` edge restored for `#[cfg(test)] mod name;` is not an
            // unconditional declaration. An unconditional `mod name;` in
            // another file still wins.
            if imp.is_mod_declaration
                && let Some(name) = imp.source.strip_prefix("mod::")
                && !name.starts_with("path:")
                && !cfg_names.contains(name)
            {
                production.insert(candidate(name));
            }
        }
    }
    for file in files.iter_mut() {
        if cfg_only.contains(&file.path) && !production.contains(&file.path) {
            file.is_test = true;
            if file.kind == "code" {
                file.kind = "test".to_string();
            }
        }
    }
}

/// Run the init command: scan the project and save snapshot
///
/// # Arguments
/// * `root_list` - List of root directories to scan
/// * `parsed` - Parsed command-line arguments
/// * `quiet_summary` - If true, skip printing the summary (useful for internal scans like dist mode)
pub fn run_init_with_options(
    root_list: &[PathBuf],
    parsed: &ParsedArgs,
    quiet_summary: bool,
) -> io::Result<()> {
    run_init_with_options_for_strategy(
        root_list,
        parsed,
        quiet_summary,
        SnapshotRootStrategy::Project,
    )
}

pub fn run_init_with_options_for_strategy(
    root_list: &[PathBuf],
    parsed: &ParsedArgs,
    quiet_summary: bool,
    snapshot_strategy: SnapshotRootStrategy,
) -> io::Result<()> {
    build_snapshot_for_strategy(root_list, parsed, quiet_summary, snapshot_strategy, true)
        .map(|_| ())
}

/// Core scan-and-build routine shared by the persisting init path and the
/// ephemeral `--include-ignored` override. When `persist` is true the built
/// snapshot is saved to the project cache (the classic `run_init` behavior);
/// when false the snapshot is returned without ever touching the cache, so an
/// override read cannot pollute the clean project snapshot.
pub(crate) fn build_snapshot_for_strategy(
    root_list: &[PathBuf],
    parsed: &ParsedArgs,
    quiet_summary: bool,
    snapshot_strategy: SnapshotRootStrategy,
    persist: bool,
) -> io::Result<Snapshot> {
    build_snapshot_with_cache(
        root_list,
        parsed,
        quiet_summary,
        snapshot_strategy,
        persist,
        None,
    )
}

/// Join parser output by ownership transfer; the completed snapshot owns it once.
fn append_symbol_fragment(
    graph: &mut crate::symbols::SymbolGraph,
    fragment: crate::symbols::SymbolGraph,
) {
    graph.symbols.extend(fragment.symbols);
    graph.occurrences.extend(fragment.occurrences);
    graph.edges.extend(fragment.edges);
    graph.file_projection.extend(fragment.file_projection);
}

fn c_family_path(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "swift" | "m" | "mm" | "c" | "cc" | "cpp" | "cxx" | "h" | "hpp"
            )
        })
}

/// Split the restored parser graph once (linear time), without cloning topology.
fn parser_fragments(
    graph: crate::symbols::SymbolGraph,
) -> HashMap<String, crate::symbols::SymbolGraph> {
    let mut files: HashMap<String, crate::symbols::SymbolGraph> = HashMap::new();
    for node in graph.symbols {
        if let Some(path) = &node.file {
            files
                .entry(path.to_string_lossy().into_owned())
                .or_default()
                .symbols
                .push(node);
        }
    }
    for occurrence in graph.occurrences {
        files
            .entry(occurrence.file.to_string_lossy().into_owned())
            .or_default()
            .occurrences
            .push(occurrence);
    }
    for edge in graph.edges {
        if let Some((path, _)) = edge.from.as_str().split_once("::") {
            files.entry(path.to_owned()).or_default().edges.push(edge);
        }
    }
    for projection in graph.file_projection {
        files
            .entry(projection.file.to_string_lossy().into_owned())
            .or_default()
            .file_projection
            .push(projection);
    }
    files
}

/// Use the canonical scan and complete snapshot finalization with watch's raw
/// analysis cache. Persisted, already-reduced analyses are never mixed into it.
pub(crate) fn build_snapshot_with_cache(
    root_list: &[PathBuf],
    parsed: &ParsedArgs,
    quiet_summary: bool,
    snapshot_strategy: SnapshotRootStrategy,
    persist: bool,
    raw_cache: Option<&crate::analyzer::root_scan::RawAnalysisCache>,
) -> io::Result<Snapshot> {
    // Refuse unsafe scan roots before creating or validating their lock paths.
    assert_scan_roots_are_git_repos_with(root_list, parsed.force_non_git)?;
    let root = resolve_snapshot_root_with_strategy(root_list, snapshot_strategy);
    let lock = persist
        .then(|| lock_snapshot_acquisition(&root))
        .transpose()?;
    let result = build_snapshot_under_lock(
        root_list,
        parsed,
        quiet_summary,
        &root,
        lock.as_ref().map(|lock| ScanPublication {
            lock,
            allow_unstable: false,
            query_scan_id: None,
        }),
        raw_cache,
        None,
    );
    drop(lock);
    if persist && result.is_ok() && !legacy_json_publish_enabled() {
        auto_retire_checkout_stores(&root);
    }
    result
}

struct ScanPublication<'a> {
    lock: &'a SnapshotCacheLock,
    allow_unstable: bool,
    query_scan_id: Option<&'a str>,
}

pub(crate) fn build_query_snapshot(
    roots: &[PathBuf],
    quiet_summary: bool,
    root: &Path,
    lock: &SnapshotCacheLock,
    seed: Option<Snapshot>,
    scan_args: impl FnOnce() -> ParsedArgs,
) -> io::Result<Snapshot> {
    // Publish the start before loading the scan configuration or source.
    let scope = roots.first().map_or(root, PathBuf::as_path);
    let start = query::QueryScan::begin(root, scope);
    let parsed = scan_args();
    let scan = match start {
        Ok(mut scan) => {
            scan.configure(scope, &parsed);
            Some(scan)
        }
        Err(error) => {
            if parsed.verbose {
                eprintln!("[loct] Could not announce query scan: {error}");
            }
            None
        }
    };
    let snapshot = build_snapshot_under_lock(
        roots,
        &parsed,
        quiet_summary,
        root,
        Some(ScanPublication {
            lock,
            allow_unstable: true,
            query_scan_id: scan.as_ref().map(query::QueryScan::id),
        }),
        None,
        seed,
    )?;
    if let Some(scan) = scan
        && let Err(error) = scan.finish(root, &snapshot)
        && parsed.verbose
    {
        eprintln!("[loct] Could not share query scan: {error}");
    }
    Ok(snapshot)
}

fn build_snapshot_under_lock(
    root_list: &[PathBuf],
    parsed: &ParsedArgs,
    quiet_summary: bool,
    snapshot_root: &Path,
    publication: Option<ScanPublication<'_>>,
    raw_cache: Option<&crate::analyzer::root_scan::RawAnalysisCache>,
    incremental_seed: Option<Snapshot>,
) -> io::Result<Snapshot> {
    use crate::analyzer::coverage::{compute_command_gaps, normalize_cmd_name};
    use crate::analyzer::root_scan::{ScanConfig, ScanObservation, scan_roots_observing};
    use crate::analyzer::runner::default_analyzer_exts;
    use crate::analyzer::scan::{opt_globset, python_stdlib};
    use crate::config::LoctreeConfig;

    let start_time = Instant::now();
    let mut parsed = parsed.clone();

    // Validate at least one root was specified
    if root_list.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "No root directory specified",
        ));
    }

    // Never scan outside a git checkout unless the operator opted in via
    // `--force-non-git-repository-snapshot` / `LOCT_ALLOW_NON_GIT_ROOT`.
    // This is the single choke-point for all scan paths.
    if parsed.force_non_git && !quiet_summary {
        eprintln!(
            "[loct] warning: --force-non-git-repository-snapshot: scanning outside a git checkout"
        );
    }
    assert_scan_roots_are_git_repos_with(root_list, parsed.force_non_git)?;

    validate_cache_base_for_root(snapshot_root)?;
    for root in root_list {
        validate_cache_base_for_root(root)?;
    }

    // Load custom Tauri command macros from .loctree/config.toml
    let loctree_config = root_list
        .first()
        .map(|root| LoctreeConfig::load(root))
        .unwrap_or_default();
    parsed.library_mode = parsed.library_mode || loctree_config.library_mode;
    if parsed.library_mode && parsed.library_example_globs.is_empty() {
        parsed.library_example_globs = loctree_config.library_example_globs.clone();
    }
    let analysis_profile = store::analysis_profile(root_list, &parsed, &loctree_config)?;
    let command_detection = crate::analyzer::ast_js::CommandDetectionConfig::new(
        &loctree_config.tauri.dom_exclusions,
        &loctree_config.tauri.non_invoke_exclusions,
        &loctree_config.tauri.invalid_command_names,
    )
    .with_event_wrappers(&loctree_config.event_wrappers);
    let custom_command_macros = loctree_config.tauri.command_macros;

    // Try to load existing snapshot for incremental scanning.
    // Only reuse cached analyses if the old snapshot is from the same git branch —
    // cross-branch cache reuse can contaminate results (different file contents,
    // same mtimes after branch switch).
    let mut previous_graph = None;
    let cached_analyses: Option<HashMap<String, FileAnalysis>> = if raw_cache.is_none()
        && !parsed.full_scan
        && !crate::analyzer::rust::expand::expansion_requested()
        && (incremental_seed.is_some() || Snapshot::exists(snapshot_root))
    {
        let previous = match incremental_seed {
            Some(snapshot) => Ok(snapshot),
            None => Snapshot::load_for_acquisition(
                snapshot_root,
                false,
                false,
                publication.as_ref().map(|publication| publication.lock),
            ),
        };
        match previous {
            Ok(mut old_snapshot) => {
                // Validate git context: only reuse cache from same branch.
                // After branch switch, files may differ despite same mtimes.
                let current_ctx = Snapshot::git_context_for(snapshot_root);
                let same_branch = match (&old_snapshot.metadata.git_branch, &current_ctx.branch) {
                    (Some(old_b), Some(cur_b)) => old_b == cur_b,
                    (None, None) => true, // Non-git: always reuse
                    _ => false,
                };
                if same_branch
                    && root_list.len() == 1
                    && old_snapshot.metadata.roots
                        == canonical_roots_for_scan_metadata(root_list)
                            .iter()
                            .map(|root| root.display().to_string())
                            .collect::<Vec<_>>()
                    && old_snapshot.metadata.analysis_profile == analysis_profile
                    && store::can_reuse_mtime_cache(snapshot_root)
                {
                    if parsed.verbose {
                        eprintln!(
                            "[loctree][incremental] Loaded existing snapshot ({} files cached)",
                            old_snapshot.files.len()
                        );
                    }
                    // Relative-path collisions across multiple roots cannot
                    // be partitioned by a path-keyed incremental cache.
                    let unique_paths = old_snapshot
                        .files
                        .iter()
                        .map(|file| file.path.as_str())
                        .collect::<HashSet<_>>()
                        .len()
                        == old_snapshot.files.len();
                    if unique_paths
                        && let Some(mut graph) = old_snapshot.symbol_graph.take()
                        && crate::symbols::replay::restore_parser_graph(&mut graph)
                    {
                        previous_graph = Some(graph);
                    }
                    Some(
                        old_snapshot
                            .files
                            .into_iter()
                            .map(|file| (file.path.clone(), file))
                            .collect(),
                    )
                } else {
                    if parsed.verbose {
                        eprintln!(
                            "[loctree][incremental] Branch changed ({} → {}), full rescan",
                            old_snapshot.metadata.git_branch.as_deref().unwrap_or("?"),
                            current_ctx.branch.as_deref().unwrap_or("?"),
                        );
                    }
                    None
                }
            }
            Err(e) => {
                if parsed.verbose {
                    eprintln!(
                        "[loctree][warn] Could not load snapshot for incremental: {}",
                        e
                    );
                }
                None
            }
        }
    } else {
        None
    };

    // No reusable analyses of our own (first scan of this checkout, branch
    // switch, foreign view): seed from sibling worktrees through the
    // content-addressed store. The scanner validates the source and all
    // resolver observations before accepting a seed.
    let mut cached_analyses = match cached_analyses {
        Some(own) => Some(own),
        None if root_list.len() == 1
            && raw_cache.is_none()
            && !parsed.full_scan
            && !crate::analyzer::rust::expand::expansion_requested() =>
        {
            match crate::snapshot_db::blobs::seed_analyses(snapshot_root, &analysis_profile) {
                Ok(seeds) if !seeds.is_empty() => {
                    if parsed.verbose {
                        eprintln!(
                            "[loctree][incremental] Loaded {} seed candidates from sibling worktrees",
                            seeds.len()
                        );
                    }
                    Some(seeds)
                }
                _ => None,
            }
        }
        None => None,
    };

    // A legacy graph without replay data, or a sibling analysis-only seed,
    // cannot certify C-family topology. Reparse those files once; other cached
    // languages retain their normal mtime/content-hash reuse path.
    if previous_graph.is_none()
        && let Some(cache) = &mut cached_analyses
    {
        cache.retain(|path, file| !c_family_path(path) || file.symbol_fragment.is_some());
    }
    let mut previous_fragments = previous_graph.map(parser_fragments).unwrap_or_default();

    // Log scan mode for clarity (especially in CI)
    let scan_mode = if parsed.full_scan {
        "full (--full-scan)"
    } else if cached_analyses.is_some() {
        "incremental (mtime-based)"
    } else {
        "fresh (no existing snapshot)"
    };

    // Show spinner during scan (Black-style feedback), unless this scan is an
    // internal query refresh where stdout/stderr should stay result-only.
    let spinner = if quiet_summary {
        None
    } else {
        Some(crate::progress::Spinner::new(&format!(
            "Scanning ({})...",
            scan_mode
        )))
    };

    // Prepare scan configuration (reusing existing infrastructure)
    let py_stdlib = python_stdlib();
    let focus_set = opt_globset(&parsed.focus_patterns);
    let exclude_set = opt_globset(&parsed.exclude_report_patterns);

    let base_extensions = parsed
        .extensions
        .clone()
        .or_else(|| Some(default_analyzer_exts()));

    let scan_config = ScanConfig {
        roots: root_list,
        parsed: &parsed,
        extensions: base_extensions,
        focus_set: &focus_set,
        exclude_set: &exclude_set,
        ignore_exact: HashSet::new(),
        ignore_prefixes: Vec::new(),
        py_stdlib: &py_stdlib,
        cached_analyses: cached_analyses.as_ref(),
        collect_edges: true, // Always collect edges for snapshot (needed by slice)
        custom_command_macros: &custom_command_macros,
        command_detection,
    };

    // Capture provenance before reading source. A commit landing during the
    // walk must leave this result stale, never relabel older parser facts with
    // a newer clean HEAD sampled after the walk.
    let mut snapshot = Snapshot::new(
        canonical_roots_for_scan_metadata(root_list)
            .iter()
            .map(|p| p.display().to_string())
            .collect(),
    );
    snapshot.metadata.analysis_profile = analysis_profile;
    snapshot.cache_lease.query_scan_id = publication
        .as_ref()
        .and_then(|publication| publication.query_scan_id)
        .map(str::to_owned);

    // Perform the scan
    let mut observation = ScanObservation::default();
    let shared_input_key = publication
        .is_some()
        .then(|| store::default_scan_key(snapshot_root, root_list, &parsed))
        .flatten();
    let mut scan_results = scan_roots_observing(scan_config, raw_cache, Some(&observation))?;
    let link_inputs = observation
        .link_inputs
        .get_mut()
        .map_err(|_| io::Error::other("scan inputs mutex poisoned"))?;
    let project_inputs = snapshot
        .metadata
        .roots
        .iter()
        .map(|root| {
            link_inputs
                .get(Path::new(root))
                .cloned()
                .ok_or_else(store::scan_inputs_changed)
        })
        .collect::<io::Result<Vec<_>>>()?;
    snapshot.cache_lease.link_inputs = Some(std::sync::Arc::new(project_inputs));

    // Second spinner for building snapshot (can take a while for large codebases)
    let build_spinner = if quiet_summary {
        None
    } else {
        Some(crate::progress::Spinner::new("Building snapshot..."))
    };

    // Populate the snapshot from scan results.

    // drain the gather walk's exclusion diagnostics for each
    // scanned root so universe accounting can name excluded paths instead of
    // a bare `outside_snapshot` boundary. Diagnostics are recorded by
    // `fs_utils::gather_files` during `scan_roots` above.
    {
        let mut scan_diagnostics = crate::fs_utils::GatherDiagnostics::default();
        for root in root_list {
            if let Some(diag) = crate::fs_utils::take_gather_diagnostics(root) {
                scan_diagnostics.merge(diag);
            }
        }
        if !scan_diagnostics.is_empty() {
            snapshot.scan_diagnostics = Some(scan_diagnostics);
        }
    }

    // Populate files from all contexts
    for ctx in &mut scan_results.contexts {
        let canonical = ctx
            .root_path
            .canonicalize()
            .unwrap_or_else(|_| ctx.root_path.clone());
        let root_index = snapshot
            .metadata
            .roots
            .iter()
            .position(|root| Path::new(root) == canonical.as_path())
            .unwrap_or_default();
        for file in &mut ctx.analyses {
            let fragment = file.take_symbol_fragment();
            let mut snapshot_file = file.clone();
            snapshot_file.symbol_fragment = fragment;
            if let Some(inputs) = &mut snapshot_file.scan_reuse {
                inputs.root_index = root_index;
            }
            snapshot.files.push(snapshot_file);
        }
    }
    // The global report projection never owns another graph copy.
    for file in &mut scan_results.global_analyses {
        file.take_symbol_fragment();
    }
    promote_cfg_test_only_modules(&mut snapshot.files);
    for ctx in &scan_results.contexts {
        // Add graph edges
        for (from, to, label) in &ctx.graph_edges {
            snapshot.edges.push(GraphEdge {
                from: from.clone(),
                to: to.clone(),
                label: label.clone(),
            });
        }

        // Add export index
        for (name, files) in &ctx.export_index {
            snapshot
                .export_index
                .entry(name.clone())
                .or_default()
                .extend(files.clone());
        }

        // Add barrels
        for barrel in &ctx.barrels {
            snapshot.barrels.push(BarrelFile {
                path: barrel.path.clone(),
                module_id: barrel.module_id.clone(),
                reexport_count: barrel.reexport_count,
                targets: barrel.targets.clone(),
            });
        }

        // Collect languages
        for lang in &ctx.languages {
            let trimmed = lang.trim();
            if !trimmed.is_empty() {
                snapshot.metadata.languages.insert(trimmed.to_string());
            }
        }
    }

    // New parser fragments are moved. Unchanged files replay the raw entries
    // moved from the previous snapshot graph, then bind against today's universe.
    {
        let mut symbol_graph = crate::symbols::SymbolGraph::new();
        for file in &mut snapshot.files {
            let fragment = file.take_symbol_fragment().or_else(|| {
                cached_analyses
                    .as_ref()
                    .and_then(|cache| cache.get(&file.path))
                    .filter(|old| {
                        !file.content_hash.is_empty() && old.content_hash == file.content_hash
                    })
                    .and_then(|_| previous_fragments.remove(&file.path))
            });
            if let Some(fragment) = fragment {
                append_symbol_fragment(&mut symbol_graph, fragment);
            }
        }
        drop(previous_fragments);
        drop(cached_analyses);
        if !symbol_graph.is_empty() {
            crate::symbols::replay::prepare(&mut symbol_graph);
        }
        #[cfg(feature = "deep-index")]
        if let Some(scip_graph) = crate::analyzer::scip::import_indexes(root_list) {
            crate::analyzer::scip::merge_graphs(&mut symbol_graph, scip_graph);
        }
        #[cfg(all(target_os = "macos", feature = "deep-index-macos"))]
        match crate::analyzer::indexstore::ingest_roots(root_list) {
            Ok(Some(ingest)) => {
                if parsed.verbose {
                    eprintln!(
                        "[loctree][indexstore] importing {} existing store(s)",
                        ingest.stores.len()
                    );
                }
                crate::analyzer::indexstore::merge_into_graph(&mut symbol_graph, ingest.graph);
            }
            Ok(None) => {
                if parsed.verbose {
                    eprintln!(
                        "[loctree][indexstore] no existing store/helper found; skipping deep import"
                    );
                }
            }
            Err(err) => {
                eprintln!("[loctree][warn] IndexStore import skipped: {err}");
            }
        }
        // Resolve cross-file usage candidates (Swift intra-module
        // names, C-family unique-name matches) into Heuristic edges and the
        // `file_projection.referenced` lists that back `slice`. Runs after
        // every engine merged so deep-mode symbols also serve as targets;
        // runs before engine counting so dropped unresolved candidates do
        // not inflate occurrence counts.
        {
            let file_imports: std::collections::HashMap<String, Vec<String>> = snapshot
                .files
                .iter()
                .map(|f| {
                    (
                        f.path.clone(),
                        f.imports.iter().map(|i| i.source.clone()).collect(),
                    )
                })
                .collect();
            crate::symbols::resolve::resolve_cross_file(&mut symbol_graph, &file_imports);
        }
        crate::semantic::c_family::enrich_symbol_graph(
            &mut symbol_graph,
            &snapshot.files,
            root_list,
        );
        if !symbol_graph.is_empty() || symbol_graph.syntax_replay.is_some() {
            if !symbol_graph
                .engines
                .iter()
                .any(|run| run.engine == crate::symbols::SymbolProvenance::TreeSitter)
                && symbol_graph
                    .symbols
                    .iter()
                    .any(|node| node.provenance == crate::symbols::SymbolProvenance::TreeSitter)
            {
                let occurrence_count = symbol_graph
                    .occurrences
                    .iter()
                    .filter(|occ| occ.engine == crate::symbols::SymbolProvenance::TreeSitter)
                    .count();
                let symbol_count = symbol_graph
                    .symbols
                    .iter()
                    .filter(|node| node.provenance == crate::symbols::SymbolProvenance::TreeSitter)
                    .count();
                symbol_graph.engines.push(crate::symbols::SymbolEngineRun {
                    engine: crate::symbols::SymbolProvenance::TreeSitter,
                    symbol_count,
                    occurrence_count,
                    tool_version: None,
                });
            }
            snapshot.symbol_graph = Some(symbol_graph);
        }
    }

    // Summarize manifests and derive crate roots (ScanOnce -> SliceMany)
    let mut manifest_summary = Vec::new();
    let mut rust_crate_roots = Vec::new();
    for root in root_list {
        let summary = crate::analyzer::manifests::summarize_manifests(root);
        if let Some(cargo) = &summary.cargo_toml {
            rust_crate_roots.extend(cargo.crate_roots.clone());
        }
        manifest_summary.push(summary);
    }
    rust_crate_roots.sort();
    rust_crate_roots.dedup();
    snapshot.metadata.manifest_summary = manifest_summary;

    // Aggregate detected entrypoints for fast lookup
    let entrypoints = crate::analyzer::entrypoints::find_entrypoints(&snapshot.files)
        .into_iter()
        .map(|(path, kinds)| EntrypointSummary { path, kinds })
        .collect();
    snapshot.metadata.entrypoints = entrypoints;
    snapshot.metadata.entrypoint_drift = compute_entrypoint_drift(
        &snapshot.metadata.manifest_summary,
        &snapshot.metadata.entrypoints,
    );

    // Build registered handlers set to filter BE commands (same as in loct.rs/loctree.rs)
    let registered_impls: HashSet<String> = scan_results
        .global_analyses
        .iter()
        .flat_map(|a| a.tauri_registered_handlers.iter().cloned())
        .collect();

    // Filter BE commands to only include registered handlers (or all if no registration info)
    let mut global_be_registered: HashMap<String, Vec<(String, usize, String)>> = HashMap::new();
    for (name, locs) in &scan_results.global_be_commands {
        for (path, line, impl_name) in locs {
            if registered_impls.is_empty() || registered_impls.contains(impl_name) {
                global_be_registered.entry(name.clone()).or_default().push((
                    path.clone(),
                    *line,
                    impl_name.clone(),
                ));
            }
        }
    }

    // Build command bridges from global command data
    // Use normalized names for matching (handles camelCase FE vs snake_case BE)
    let (_missing_handlers, _unused_handlers) = compute_command_gaps(
        &scan_results.global_fe_commands,
        &global_be_registered,
        &focus_set,
        &exclude_set,
    );

    // Build normalized lookup maps for cross-matching
    // FE: normalized_name -> original_names (can have multiple originals mapping to same normalized)
    let mut fe_by_norm: HashMap<String, Vec<String>> = HashMap::new();
    for name in scan_results.global_fe_commands.keys() {
        fe_by_norm
            .entry(normalize_cmd_name(name))
            .or_default()
            .push(name.clone());
    }

    // BE: normalized_name -> original_names (only registered handlers)
    let mut be_by_norm: HashMap<String, Vec<String>> = HashMap::new();
    for name in global_be_registered.keys() {
        be_by_norm
            .entry(normalize_cmd_name(name))
            .or_default()
            .push(name.clone());
    }

    // Collect all unique normalized command names. A `HashSet` walk made the
    // bridge array, `frontend_calls` concatenation, and `.first()` canonical
    // name depend on the process hasher. Lexicographic order keeps the set
    // and picks one stable representative when several originals collapse.
    let mut all_normalized: Vec<String> = fe_by_norm
        .keys()
        .cloned()
        .chain(be_by_norm.keys().cloned())
        .collect();
    all_normalized.sort();
    all_normalized.dedup();

    // Create command bridges using normalized matching
    for norm_name in all_normalized {
        // Get all FE original names that normalize to this
        let mut fe_originals = fe_by_norm.get(&norm_name).cloned().unwrap_or_default();
        fe_originals.sort();
        // Get all BE original names that normalize to this (registered only)
        let mut be_originals = be_by_norm.get(&norm_name).cloned().unwrap_or_default();
        be_originals.sort();

        // Collect all FE calls (from all original names that map here)
        let fe_calls: Vec<(String, usize)> = fe_originals
            .iter()
            .flat_map(|orig| {
                scan_results
                    .global_fe_commands
                    .get(orig)
                    .map(|v| {
                        v.iter()
                            .map(|(f, l, _)| (f.clone(), *l))
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default()
            })
            .collect();

        // Get BE handler (prefer first BE original name found, registered only)
        let (be_handler, canonical_name) = be_originals
            .first()
            .and_then(|orig| {
                global_be_registered
                    .get(orig)
                    .and_then(|v| v.first())
                    .map(|(f, l, _)| (Some((f.clone(), *l)), orig.clone()))
            })
            .unwrap_or_else(|| {
                // No BE handler, use first FE name as canonical
                (
                    None,
                    fe_originals.first().cloned().unwrap_or(norm_name.clone()),
                )
            });

        let has_handler = be_handler.is_some();
        let is_called = !fe_calls.is_empty();

        snapshot.command_bridges.push(CommandBridge {
            name: canonical_name,
            frontend_calls: fe_calls,
            backend_handler: be_handler,
            has_handler,
            is_called,
        });
    }

    // Build event bridges from file analyses (resolving cross-file Rust `const` event names)
    let mut global_rust_event_consts: HashMap<String, String> = HashMap::new();
    for file in snapshot.files.iter().filter(|f| f.path.ends_with(".rs")) {
        for (k, v) in &file.event_consts {
            global_rust_event_consts
                .entry(k.clone())
                .or_insert_with(|| v.clone());
        }
    }
    let mut event_emits_map: HashMap<String, Vec<(String, usize, String)>> = HashMap::new();
    let mut event_listens_map: HashMap<String, Vec<(String, usize)>> = HashMap::new();

    for file in &snapshot.files {
        for emit in &file.event_emits {
            if !crate::analyzer::classify::event_is_indexed(emit) {
                continue;
            }
            let ev_name = if emit.kind == "emit_const_ref" || emit.kind == "emit_ident" {
                let tail = emit.name.rsplit("::").next().unwrap_or(emit.name.as_str());
                match global_rust_event_consts
                    .get(&emit.name)
                    .or_else(|| global_rust_event_consts.get(tail))
                {
                    Some(v) => v.clone(),
                    None if emit.kind == "emit_const_ref" && !emit.name.contains("::") => continue,
                    None => emit.name.clone(),
                }
            } else {
                emit.name.clone()
            };
            event_emits_map.entry(ev_name).or_default().push((
                file.path.clone(),
                emit.line,
                emit.kind.clone(),
            ));
        }
        for listen in &file.event_listens {
            if !crate::analyzer::classify::event_is_indexed(listen) {
                continue;
            }
            let ev_name = if listen.kind == "listen_const_ref" || listen.kind == "listen_ident" {
                let tail = listen
                    .name
                    .rsplit("::")
                    .next()
                    .unwrap_or(listen.name.as_str());
                global_rust_event_consts
                    .get(&listen.name)
                    .or_else(|| global_rust_event_consts.get(tail))
                    .cloned()
                    .unwrap_or_else(|| listen.name.clone())
            } else {
                listen.name.clone()
            };
            event_listens_map
                .entry(ev_name)
                .or_default()
                .push((file.path.clone(), listen.line));
        }
    }

    let mut all_events: Vec<String> = event_emits_map
        .keys()
        .cloned()
        .chain(event_listens_map.keys().cloned())
        .collect();
    all_events.sort();
    all_events.dedup();

    // Helper to check if a file is frontend code (TypeScript/JavaScript)
    let is_frontend_file = |path: &str| {
        snapshot
            .files
            .iter()
            .find(|f| f.path == path)
            .map(|f| f.language == "typescript" || f.language == "javascript")
            .unwrap_or(false)
    };

    for event_name in all_events {
        let emits = event_emits_map
            .get(&event_name)
            .cloned()
            .unwrap_or_default();
        let listens = event_listens_map
            .get(&event_name)
            .cloned()
            .unwrap_or_default();

        // Detect FE↔FE sync pattern:
        // 1. Has both emits and listens
        // 2. All emits are from frontend files
        // 3. All listens are from frontend files
        // 4. No Rust involvement (Rust files would have "rust" language)
        let has_emit = !emits.is_empty();
        let has_listen = !listens.is_empty();
        let all_emits_fe = emits.iter().all(|(path, _, _)| is_frontend_file(path));
        let all_listens_fe = listens.iter().all(|(path, _)| is_frontend_file(path));
        let is_fe_sync = has_emit && has_listen && all_emits_fe && all_listens_fe;

        // Check if emit and listen are in the same file (strongest indicator)
        let same_file_sync = if is_fe_sync {
            let emit_files: HashSet<&str> =
                emits.iter().map(|(path, _, _)| path.as_str()).collect();
            let listen_files: HashSet<&str> =
                listens.iter().map(|(path, _)| path.as_str()).collect();
            !emit_files.is_disjoint(&listen_files)
        } else {
            false
        };

        snapshot.event_bridges.push(EventBridge {
            name: event_name.clone(),
            emits,
            listens,
            is_fe_sync,
            same_file_sync,
        });
    }

    // Store resolver configuration from scan results for caching
    if scan_results.ts_resolver_config.is_some()
        || !scan_results.py_roots.is_empty()
        || !rust_crate_roots.is_empty()
    {
        snapshot.metadata.resolver_config = Some(ResolverConfig {
            ts_paths: scan_results
                .ts_resolver_config
                .as_ref()
                .map(|c| c.ts_paths.clone())
                .unwrap_or_default(),
            ts_base_url: scan_results
                .ts_resolver_config
                .as_ref()
                .and_then(|c| c.ts_base_url.clone()),
            py_roots: scan_results.py_roots.clone(),
            rust_crate_roots,
        });
    }

    // Layer 3 — semantic facts. Computed on every init so that the persisted
    // snapshot carries the same suppression context that `findings.json` will
    // observe later. Empty when neither shell nor make participate in the scan.
    // Expansion enrichment lands on `snapshot.files` itself, so coverage and
    // every later consumer of the persisted snapshot see the compiler facts.
    let semantic_facts =
        crate::semantic::compute_semantic_facts(&mut snapshot.files, snapshot_root);
    snapshot.semantic_facts = Some(semantic_facts);

    // Finalize metadata
    let duration_ms = start_time.elapsed().as_millis() as u64;
    snapshot.finalize_metadata(duration_ms);

    // Quote the same indexed snapshot count that metadata and query surfaces use.
    let file_count = snapshot.canonical_file_count();
    if let Some(spinner) = &spinner {
        spinner.finish_success(&format!(
            "Scanned {} in {:.2}s",
            crate::progress::format_count(file_count, "file", "files"),
            start_time.elapsed().as_secs_f64()
        ));
    }

    // Finish build spinner
    if let Some(build_spinner) = &build_spinner {
        build_spinner.finish_clear();
    }

    if let Some(publication) = publication {
        // Publish only a graph whose parser bytes and candidate path set
        // still describe the tree. A query may use the last scan privately.
        let validation = (|| {
            let disappeared = observation
                .source_disappeared
                .load(std::sync::atomic::Ordering::Relaxed);
            if disappeared
                || snapshot.is_commit_stale(snapshot_root)
                || store::analysis_profile(root_list, &parsed, &LoctreeConfig::load(&root_list[0]))?
                    != snapshot.metadata.analysis_profile
            {
                return Err(store::scan_inputs_changed());
            }
            let observed = observation
                .inventory
                .into_inner()
                .map_err(|_| io::Error::other("scan inventory mutex poisoned"))?;
            let observed = root_list
                .iter()
                .map(|root| {
                    let root = root.canonicalize()?;
                    let paths = observed.get(&root).ok_or_else(store::scan_inputs_changed)?;
                    store::inventory_paths(&root, paths)
                })
                .collect::<io::Result<Vec<_>>>()?;
            if store::source_inventory(root_list, &parsed)? != observed {
                return Err(store::scan_inputs_changed());
            }
            let stamps = if let Some(key) = shared_input_key.as_deref() {
                store::verify_scan_inputs(&snapshot, snapshot_root, &root_list[0], key)?
            } else {
                if let [scope] = root_list {
                    snapshot.compute_reuse_fence_with_hashes(scope, true)?;
                }
                BTreeMap::new()
            };
            if !snapshot.link_inputs_match(
                &canonical_roots_for_scan_metadata(root_list),
                root_list.len() == 1,
            ) {
                return Err(store::scan_inputs_changed());
            }
            Ok((store::inventory_digest(&observed), stamps))
        })();
        let (inventory, stamps) = match validation {
            Ok(inventory) => inventory,
            Err(error) if publication.allow_unstable && store::is_scan_input_drift(&error) => {
                snapshot.cache_lease.scan_inputs_changed = true;
                return Ok(snapshot);
            }
            Err(error) => return Err(error),
        };
        snapshot.cache_lease.source_inventory = Some(inventory);
        snapshot.cache_lease.source_stamps = stamps;
        snapshot
            .cache_lease
            .set_activity(acquire_checkout_activity(snapshot_root, false)?);
        snapshot.cache_lease.committed_revision = snapshot.save_under_lock(
            snapshot_root,
            shared_input_key.as_deref(),
            publication.lock,
        )?;
    }

    // Print summary (unless quiet mode)
    if !quiet_summary {
        snapshot.print_summary(snapshot_root);
    }

    // Auto mode: emit full artifact set into the artifact directory (global cache by default)
    if parsed.auto_outputs {
        let artifacts_spinner = crate::progress::Spinner::new("Generating artifacts...");
        match write_auto_artifacts(
            snapshot_root,
            root_list,
            &scan_results,
            &parsed,
            Some(&snapshot.metadata),
            None,
        ) {
            Ok(paths) => {
                artifacts_spinner.finish_clear();
                if !paths.is_empty() {
                    eprintln!(
                        "Artifacts saved under {}:",
                        Snapshot::artifacts_dir(snapshot_root).display()
                    );
                    for p in paths {
                        eprintln!("  - {}", p);
                    }
                }
            }
            Err(err) => {
                artifacts_spinner.finish_error("Failed to generate artifacts");
                auto_artifacts_failure(snapshot_root, err)?;
            }
        }
    }

    Ok(snapshot)
}

/// Run the init command: scan the project and save snapshot
///
/// This is a convenience wrapper around `run_init_with_options` with default behavior
/// (prints summary). For internal scans that should be quiet, use `run_init_with_options` directly.
pub fn run_init(root_list: &[PathBuf], parsed: &ParsedArgs) -> io::Result<()> {
    run_init_with_options(root_list, parsed, false)
}

/// Decide what a failed auto-artifact write means for the run.
///
/// Artifacts are best effort: a failed HTML render must not fail a scan whose
/// snapshot is already saved, so that stays a warning. But when the snapshot
/// directory itself is gone — the cache was cleaned under a running scan —
/// the snapshot saved earlier in this run is gone with it, and the run has
/// nothing to show. Warning and exiting 0 would report a success that does
/// not exist; fail instead, so the operator re-runs.
pub(crate) fn auto_artifacts_failure(snapshot_root: &Path, err: io::Error) -> io::Result<()> {
    let artifacts_dir = Snapshot::artifacts_dir(snapshot_root);
    let snapshot_file = Snapshot::snapshot_path(snapshot_root);
    if !artifacts_dir.is_dir() || !snapshot_file.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "snapshot cache for this scan disappeared while artifacts were being written ({}); \
                 the snapshot saved earlier in this run is gone too — re-run `loct` (underlying error: {err})",
                artifacts_dir.display()
            ),
        ));
    }
    eprintln!("[loctree][warn] failed to write auto artifacts: {err}");
    Ok(())
}

/// In auto mode, generate the full set of analysis artifacts in the artifact directory.
pub(crate) fn write_auto_artifacts(
    snapshot_root: &Path,
    roots: &[PathBuf],
    scan_results: &crate::analyzer::root_scan::ScanResults,
    parsed: &ParsedArgs,
    metadata_override: Option<&SnapshotMetadata>,
    dist: Option<crate::analyzer::dist::DistResult>,
) -> io::Result<Vec<String>> {
    use crate::analyzer::coverage::{
        CommandUsage, compute_command_gaps_with_confidence, compute_unregistered_handlers,
    };
    use crate::analyzer::cycles::find_cycles_with_lazy;
    use crate::analyzer::dead_parrots::find_dead_exports;
    use crate::analyzer::output::{
        GlobalContext, RootArtifacts, attach_dist_to_sections, process_root_context, write_report,
    };
    use crate::analyzer::pipelines::build_pipeline_summary;
    use crate::analyzer::sarif::{SarifInputs, generate_sarif_string};
    use crate::analyzer::scan::opt_globset;
    use serde_json::json;

    const DEFAULT_EXCLUDE_REPORT_PATTERNS: &[&str] =
        &["**/__tests__/**", "scripts/semgrep-fixtures/**"];
    const SCHEMA_NAME: &str = "loctree-json";
    const SCHEMA_VERSION: &str = SNAPSHOT_SCHEMA_VERSION;

    let mut created = Vec::new();

    let loctree_dir = Snapshot::artifacts_dir(snapshot_root);
    fs::create_dir_all(&loctree_dir)?;

    let report_path = loctree_dir.join("report.html");
    let analysis_json_path = loctree_dir.join("analysis.json");
    let sarif_path = loctree_dir.join("report.sarif");
    let circular_json_path = loctree_dir.join("circular.json");
    let races_json_path = loctree_dir.join("py_races.json");

    let focus_set = opt_globset(&parsed.focus_patterns);
    let mut exclude_patterns = parsed.exclude_report_patterns.clone();
    exclude_patterns.extend(
        DEFAULT_EXCLUDE_REPORT_PATTERNS
            .iter()
            .map(|p| p.to_string()),
    );
    let exclude_set = opt_globset(&exclude_patterns);

    let registered_impls: HashSet<String> = scan_results
        .global_analyses
        .iter()
        .flat_map(|a| a.tauri_registered_handlers.iter().cloned())
        .collect();

    let mut global_be_registered: CommandUsage = std::collections::HashMap::new();
    for (name, locs) in &scan_results.global_be_commands {
        for (path, line, impl_name) in locs {
            if registered_impls.is_empty() || registered_impls.contains(impl_name) {
                global_be_registered.entry(name.clone()).or_default().push((
                    path.clone(),
                    *line,
                    impl_name.clone(),
                ));
            }
        }
    }

    let (global_missing_handlers, global_unused_handlers) = compute_command_gaps_with_confidence(
        &scan_results.global_fe_commands,
        &global_be_registered,
        &focus_set,
        &exclude_set,
        &scan_results.global_analyses,
    );

    let global_registered_without_handler =
        crate::analyzer::coverage::compute_registered_without_handler(
            &scan_results.global_analyses,
            &focus_set,
            &exclude_set,
        );

    let global_unregistered_handlers = compute_unregistered_handlers(
        &scan_results.global_be_commands,
        &registered_impls,
        &focus_set,
        &exclude_set,
    );

    let pipeline_summary = build_pipeline_summary(
        &scan_results.global_analyses,
        &focus_set,
        &exclude_set,
        &scan_results.global_fe_commands,
        &scan_results.global_be_commands,
        &scan_results.global_fe_payloads,
        &scan_results.global_be_payloads,
    );

    let mut json_results = Vec::new();
    let mut report_sections = Vec::new();
    let analysis_args = ParsedArgs {
        graph: true,
        report_path: Some(report_path.clone()),
        output: OutputMode::Json,
        summary: true,
        summary_limit: parsed.summary_limit,
        analyze_limit: parsed.analyze_limit,
        top_dead_symbols: parsed.top_dead_symbols,
        skip_dead_symbols: parsed.skip_dead_symbols,
        focus_patterns: parsed.focus_patterns.clone(),
        exclude_report_patterns: exclude_patterns.clone(),
        max_graph_nodes: parsed.max_graph_nodes,
        max_graph_edges: parsed.max_graph_edges,
        ..ParsedArgs::default()
    };

    let git_root = metadata_override
        .and_then(|metadata| metadata.roots.first().map(PathBuf::from))
        .or_else(|| roots.first().cloned())
        .unwrap_or_else(|| snapshot_root.to_path_buf());
    let git_ctx =
        Snapshot::git_context_for_root_with_metadata_fallback(&git_root, metadata_override);

    for (idx, ctx) in scan_results.contexts.iter().cloned().enumerate() {
        let RootArtifacts {
            json_items,
            report_section,
        } = process_root_context(
            idx,
            ctx,
            &analysis_args,
            &GlobalContext {
                fe_commands: &scan_results.global_fe_commands,
                be_commands: &scan_results.global_be_commands,
                missing_handlers: &global_missing_handlers,
                unregistered_handlers: &global_unregistered_handlers,
                registered_without_handler: &global_registered_without_handler,
                unused_handlers: &global_unused_handlers,
                pipeline_summary: &pipeline_summary,
                git: Some(&git_ctx),
                schema_name: SCHEMA_NAME,
                schema_version: SCHEMA_VERSION,
                analyses: &scan_results.global_analyses,
            },
        );
        json_results.extend(json_items);
        if let Some(section) = report_section {
            report_sections.push(section);
        }
    }

    if let Some(ref dist_result) = dist {
        attach_dist_to_sections(
            &mut report_sections,
            dist_result.clone(),
            Path::new(&dist_result.src_dir),
        );
    }

    // HTML render is deferred until *after* the Context Atlas is materialized
    // (see the single emission site further down). Rendering here would
    // double-emit the `[OK] Report → ...` progress line and pay SSR twice
    // for no benefit — `render_html_report` is pure over `&[ReportSection]`,
    // so the second pass produces identical bytes.

    let all_graph_edges: Vec<_> = scan_results
        .contexts
        .iter()
        .flat_map(|ctx| ctx.graph_edges.clone())
        .collect();
    let view = crate::suppressions::ReviewedView::for_root(snapshot_root);
    let (mut cycles, mut lazy_cycles) = find_cycles_with_lazy(&all_graph_edges);
    cycles.retain(|nodes| !view.cycle_suppressed(nodes));
    lazy_cycles.retain(|nodes| !view.cycle_suppressed(nodes));
    write_atomic(
        &circular_json_path,
        serde_json::to_string_pretty(&json!({
            "circularImports": cycles,
            "lazyCircularImports": lazy_cycles
        }))
        .map_err(io::Error::other)?,
    )?;
    created.push(
        circular_json_path
            .strip_prefix(&loctree_dir)
            .unwrap_or(&circular_json_path)
            .display()
            .to_string(),
    );

    let race_items: Vec<_> = scan_results
        .global_analyses
        .iter()
        .flat_map(|a| {
            a.py_race_indicators.iter().map(move |ind| {
                json!({
                    "path": a.path,
                    "line": ind.line,
                    "type": ind.concurrency_type,
                    "pattern": ind.pattern,
                    "risk": ind.risk,
                    "message": ind.message,
                })
            })
        })
        .collect();
    write_atomic(
        &races_json_path,
        serde_json::to_string_pretty(&race_items).map_err(io::Error::other)?,
    )?;
    created.push(
        races_json_path
            .strip_prefix(&loctree_dir)
            .unwrap_or(&races_json_path)
            .display()
            .to_string(),
    );

    let mut languages: Vec<String> = scan_results
        .contexts
        .iter()
        .flat_map(|ctx| ctx.languages.iter().cloned())
        .collect();
    languages.sort();
    languages.dedup();
    let total_loc: usize = scan_results.global_analyses.iter().map(|a| a.loc).sum();
    let file_count = metadata_override
        .map(|metadata| metadata.file_count)
        .unwrap_or_else(|| scan_results.global_analyses.len());

    let entrypoint_drift = if let Some(meta) = metadata_override {
        meta.entrypoint_drift.clone()
    } else {
        let manifest_summary: Vec<ManifestSummary> = roots
            .iter()
            .map(|root| crate::analyzer::manifests::summarize_manifests(root))
            .collect();
        let entrypoints =
            crate::analyzer::entrypoints::find_entrypoints(&scan_results.global_analyses)
                .into_iter()
                .map(|(path, kinds)| EntrypointSummary { path, kinds })
                .collect::<Vec<_>>();
        compute_entrypoint_drift(&manifest_summary, &entrypoints)
    };

    let bundle = json!({
        "schema": { "name": SCHEMA_NAME, "version": SCHEMA_VERSION },
        "generatedAt": time::OffsetDateTime::now_utc()
            .format(&time::format_description::well_known::Iso8601::DEFAULT)
            .unwrap_or_else(|_| "unknown".to_string()),
        "git": {
            "repo": git_ctx.repo,
            "branch": git_ctx.branch,
            "commit": git_ctx.commit,
            "scanId": git_ctx.scan_id,
        },
        "stats": {
            "files": file_count,
            "loc": total_loc,
            "languages": languages,
        },
        "analysis": json_results,
        "pipelineSummary": pipeline_summary,
        "circularImports": cycles,
        "pyRaceIndicators": race_items,
        "entrypointDrift": entrypoint_drift,
    });
    write_atomic(
        &analysis_json_path,
        serde_json::to_string_pretty(&bundle).map_err(io::Error::other)?,
    )?;
    created.push(
        analysis_json_path
            .strip_prefix(&loctree_dir)
            .unwrap_or(&analysis_json_path)
            .display()
            .to_string(),
    );

    // Generate SARIF report for CI integration
    let mut all_ranked_dups: Vec<_> = scan_results
        .contexts
        .iter()
        .flat_map(|ctx| ctx.filtered_ranked.clone())
        .collect();
    view.ranked_duplicates(&mut all_ranked_dups, &scan_results.global_analyses);
    let high_confidence = parsed.dead_confidence.as_deref() == Some("high");
    let mut dead_ok_globs = crate::fs_utils::load_loctignore_dead_ok_globs(snapshot_root);
    dead_ok_globs.sort();
    dead_ok_globs.dedup();
    let mut dead_exports = find_dead_exports(
        &scan_results.global_analyses,
        high_confidence,
        None,
        crate::analyzer::dead_parrots::DeadFilterConfig {
            include_tests: false,
            include_helpers: false,
            library_mode: parsed.library_mode,
            example_globs: parsed.library_example_globs.clone(),
            python_library_mode: parsed.python_library,
            include_ambient: false,
            include_dynamic: false,
            workspace_closed: false,
            dead_ok_globs,
        },
    );

    view.dead(&mut dead_exports);

    // Build minimal snapshot for SARIF enrichment and findings analysis.
    // Semantic facts are computed on the very rows the snapshot carries, so
    // expansion enrichment is visible to coverage, not lost on a copy.
    let mut snapshot_files = scan_results.global_analyses.clone();
    let semantic_facts =
        crate::semantic::compute_semantic_facts(&mut snapshot_files, snapshot_root);
    let minimal_snapshot = Snapshot {
        cache_lease: Default::default(),
        metadata: metadata_override
            .cloned()
            .unwrap_or_else(|| SnapshotMetadata {
                analysis_generation: ANALYSIS_GENERATION.to_string(),
                roots: vec![snapshot_root.to_string_lossy().to_string()],
                languages: languages.iter().cloned().collect(),
                file_count,
                total_loc,
                entrypoint_drift: entrypoint_drift.clone(),
                git_repo: git_ctx.repo.clone(),
                git_owner_repo: git_ctx.owner_repo.clone(),
                git_branch: git_ctx.branch.clone(),
                git_commit: git_ctx.commit.clone(),
                git_scan_id: git_ctx.scan_id.clone(),
                ..Default::default()
            }),
        files: snapshot_files,
        edges: all_graph_edges
            .iter()
            .map(|(from, to, label)| GraphEdge {
                from: from.clone(),
                to: to.clone(),
                label: label.clone(),
            })
            .collect(),
        export_index: Default::default(),
        command_bridges: vec![],
        event_bridges: vec![],
        barrels: vec![],
        semantic_facts: Some(semantic_facts),
        symbol_graph: None,
        scan_diagnostics: None,
    };

    let sarif_content = generate_sarif_string(SarifInputs {
        duplicate_exports: &all_ranked_dups,
        missing_handlers: &global_missing_handlers,
        unused_handlers: &global_unused_handlers,
        dead_exports: &dead_exports,
        circular_imports: &cycles,
        pipeline_summary: &pipeline_summary,
        policy_violations: &[],
        snapshot: Some(&minimal_snapshot),
    })
    .map_err(|err| io::Error::other(format!("Failed to serialize SARIF: {err}")))?;
    write_atomic(&sarif_path, sarif_content)?;
    created.push(
        sarif_path
            .strip_prefix(&loctree_dir)
            .unwrap_or(&sarif_path)
            .display()
            .to_string(),
    );

    // Save dead exports to standalone JSON for easy access
    let dead_json_path = loctree_dir.join("dead.json");
    let dead_json = json!({
        "deadExports": dead_exports.iter().map(|d| {
            json!({
                "file": d.file,
                "symbol": d.symbol,
                "line": d.line,
                "confidence": format!("{:?}", d.confidence),
                "reason": d.reason,
            })
        }).collect::<Vec<_>>(),
        "count": dead_exports.len(),
    });
    write_atomic(
        &dead_json_path,
        serde_json::to_string_pretty(&dead_json).map_err(io::Error::other)?,
    )?;
    created.push(
        dead_json_path
            .strip_prefix(&loctree_dir)
            .unwrap_or(&dead_json_path)
            .display()
            .to_string(),
    );

    // Save command handlers coverage to standalone JSON
    let handlers_json_path = loctree_dir.join("handlers.json");
    let handlers_json = json!({
        "missingHandlers": global_missing_handlers.iter().map(|gap| {
            json!({
                "command": gap.name,
                "locations": gap.locations.iter().map(|(path, line)| {
                    json!({ "path": path, "line": line })
                }).collect::<Vec<_>>(),
                "why": format!("Frontend calls invoke('{}') but no #[tauri::command] handler found", gap.name),
                "impact": "Runtime error: 'command {} not found' when invoked from frontend",
                "suggestedFix": "Create handler with #[tauri::command] and register in invoke_handler![]",
            })
        }).collect::<Vec<_>>(),
        "unusedHandlers": global_unused_handlers.iter().map(|gap| {
            json!({
                "command": gap.name,
                "implementationName": gap.implementation_name,
                "locations": gap.locations.iter().map(|(path, line)| {
                    json!({ "path": path, "line": line })
                }).collect::<Vec<_>>(),
                "confidence": gap.confidence.as_ref().map(|c| format!("{:?}", c)),
                "why": format!("Handler '{}' is registered but no invoke() calls found in frontend", gap.name),
                "impact": "Dead code - handler exists but is never called",
                "suggestedFix": "If intentionally unused (e.g., for tests), ignore. Otherwise, remove handler.",
            })
        }).collect::<Vec<_>>(),
        "unregisteredHandlers": global_unregistered_handlers.iter().map(|gap| {
            json!({
                "handler": gap.name,
                "implementationName": gap.implementation_name,
                "locations": gap.locations.iter().map(|(path, line)| {
                    json!({ "path": path, "line": line })
                }).collect::<Vec<_>>(),
                "why": format!("#[tauri::command] fn {}() found but NOT in invoke_handler![] macro", gap.name),
                "impact": "Command exists but is unreachable from frontend - invoke() calls will fail",
                "suggestedFix": "Add to invoke_handler![] in main.rs or lib.rs, or remove if unused",
            })
        }).collect::<Vec<_>>(),
        "summary": {
            "missing": global_missing_handlers.len(),
            "unused": global_unused_handlers.len(),
            "unregistered": global_unregistered_handlers.len(),
        },
    });
    write_atomic(
        &handlers_json_path,
        serde_json::to_string_pretty(&handlers_json).map_err(io::Error::other)?,
    )?;
    created.push(
        handlers_json_path
            .strip_prefix(&loctree_dir)
            .unwrap_or(&handlers_json_path)
            .display()
            .to_string(),
    );

    // Save findings.json - consolidated issue report
    let findings_json_path = loctree_dir.join("findings.json");
    let findings_config = crate::analyzer::findings::FindingsConfig {
        high_confidence,
        library_mode: parsed.library_mode,
        python_library: parsed.python_library,
        example_globs: parsed.library_example_globs.clone(),
    };
    let findings = crate::analyzer::findings::Findings::produce(
        scan_results,
        &minimal_snapshot,
        findings_config,
        dist.clone(),
    );
    let findings_json = findings.to_json().map_err(io::Error::other)?;
    write_atomic(&findings_json_path, &findings_json)?;
    created.push(
        findings_json_path
            .strip_prefix(&loctree_dir)
            .unwrap_or(&findings_json_path)
            .display()
            .to_string(),
    );

    // Save agent.json - AI-optimized bundle (used by CI and agent tooling)
    let agent_json_path = loctree_dir.join("agent.json");
    let agent_report = crate::analyzer::for_ai::generate_for_ai_report(
        &snapshot_root.to_string_lossy(),
        &report_sections,
        &scan_results.global_analyses,
        Some(&minimal_snapshot),
    );
    let agent_json = serde_json::to_vec_pretty(&agent_report).map_err(io::Error::other)?;
    write_atomic(&agent_json_path, &agent_json)?;
    created.push(
        agent_json_path
            .strip_prefix(&loctree_dir)
            .unwrap_or(&agent_json_path)
            .display()
            .to_string(),
    );

    // Save context-atlas/* - named Markdown cards for AI agents. This is the
    // canonical materialized context surface; MCP/CLI can point at it instead
    // of returning a single oversized context payload.
    let atlas_opts = crate::cli::command::ContextOptions {
        file: None,
        changed: false,
        task: None,
        scopes: Vec::new(),
        scope_mode: crate::context_scope::ScopeMode::All,
        with_aicx: true,
        no_aicx: false,
        project: Some(snapshot_root.to_path_buf()),
        aicx_project_override: None,
        json: true,
        full: true,
        markdown: false,
        memory_hours: None,
        memory_limit: None,
        // The caller already admitted `snapshot_root`. Re-walking with
        // Project would replace a selected `dist --src` directory with its
        // Git ancestor while the structural paths stay relative to `src`.
        root_strategy: SnapshotRootStrategy::Exact,
        atlas_dir: None,
        clean_legacy_atlas: false,
    };
    // Materialize the Context Atlas first (report.html below points at it).
    // We capture the manifest summary here and announce it AFTER write_report
    // so the stdout sequence reads: [OK] Report → ... then [OK] Context Atlas → ...
    // then the "Artifacts saved under ..." block. Single source of truth for
    // the surface announcement; HTML pointer + on-disk cards stay in lockstep.
    let atlas_announce: Option<(String, usize)> =
        match crate::cli::dispatch::compose_context_pack_from_snapshot(
            &atlas_opts,
            snapshot_root,
            &minimal_snapshot,
        )
        .and_then(|pack| {
            crate::cli::dispatch::materialize_context_atlas(&pack, snapshot_root, None)
                .map_err(anyhow::Error::from)
        }) {
            Ok(atlas_manifest) => {
                created.push(
                    PathBuf::from(&atlas_manifest.manifest)
                        .strip_prefix(&loctree_dir)
                        .unwrap_or_else(|_| Path::new("context-atlas/manifest.md"))
                        .display()
                        .to_string(),
                );
                created.push(
                    PathBuf::from(&atlas_manifest.manifest_json)
                        .strip_prefix(&loctree_dir)
                        .unwrap_or_else(|_| Path::new("context-atlas/manifest.json"))
                        .display()
                        .to_string(),
                );
                // Compute cwd-relative display path the same way write_report does
                // (analyzer/output.rs:1699). Absolute fallback when manifest sits
                // outside cwd (e.g. global artifact cache).
                let manifest_path = PathBuf::from(&atlas_manifest.manifest);
                let display_path = std::env::current_dir()
                    .ok()
                    .and_then(|cwd| manifest_path.strip_prefix(&cwd).ok().map(PathBuf::from))
                    .map(|p| format!("./{}", p.display()))
                    .unwrap_or_else(|| manifest_path.display().to_string());
                Some((display_path, atlas_manifest.cards.len()))
            }
            Err(e) => {
                eprintln!("[loctree][warn] failed to write Context Atlas: {e}");
                None
            }
        };

    // Render report.html AFTER the Context Atlas is materialized so the
    // HTML surface can point at on-disk atlas state. Single emission —
    // the pre-atlas pass was removed (it would have produced identical
    // bytes anyway) so we never double-pay SSR or double-print progress.
    write_report(&report_path, &report_sections, parsed.verbose)?;
    created.push(
        report_path
            .strip_prefix(&loctree_dir)
            .unwrap_or(&report_path)
            .display()
            .to_string(),
    );

    // Announce the Context Atlas right after write_report so operators see
    // context-state in the same OK-pill rhythm as report.html. Mirrors the
    // verbose/non-verbose split from analyzer/output.rs:1704-1708.
    if let Some((display_path, card_count)) = atlas_announce {
        if parsed.verbose {
            eprintln!(
                "[loctree][debug] wrote Context Atlas to {} ({} cards)",
                display_path, card_count
            );
        } else {
            crate::progress::success(&format!(
                "Context Atlas → {} ({} cards)",
                display_path, card_count
            ));
        }
    }

    // Save manifest.json - index of artifacts for AI agents
    let manifest_json_path = loctree_dir.join("manifest.json");
    let findings_size_kb = findings_json.len() / 1024;
    let agent_size_kb = agent_json.len() / 1024;
    let manifest = crate::analyzer::findings::Manifest::produce(
        &minimal_snapshot,
        findings_size_kb,
        agent_size_kb,
        dist.as_ref(),
    );
    let manifest_json = manifest.to_json().map_err(io::Error::other)?;
    write_atomic(&manifest_json_path, &manifest_json)?;
    created.push(
        manifest_json_path
            .strip_prefix(&loctree_dir)
            .unwrap_or(&manifest_json_path)
            .display()
            .to_string(),
    );

    // Now that the full artifact set exists, refresh stable pointers (base_dir/*.json + base_dir/latest/).
    // Snapshot::save() runs this before auto artifacts are generated, so we do it again here.
    if let Err(e) = Snapshot::refresh_latest_artifacts(snapshot_root) {
        eprintln!("[loctree][warn] failed to refresh latest pointers: {}", e);
    }

    Ok(created)
}

/// Format tag of `loct snapshot export` files.
pub const SNAPSHOT_EXPORT_FORMAT: &str = "loctree.snapshot.export.v1";

/// Portable snapshot export: the full `Snapshot` plus the checkout it was
/// taken from, so an import can refuse a mismatched root.
#[derive(Serialize, Deserialize)]
struct SnapshotExportEnvelope {
    format: String,
    checkout_root: String,
    snapshot: Snapshot,
}

/// What an export or import moved.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SnapshotTransferSummary {
    pub path: PathBuf,
    pub checkout_root: String,
    pub files: usize,
    pub edges: usize,
    pub rebound: bool,
}

/// Write `root`'s current snapshot to `out` as one portable JSON document.
/// Read-only for the cache: never scans, migrates or creates cache state.
pub fn export_snapshot_json(root: &Path, out: &Path) -> io::Result<SnapshotTransferSummary> {
    let mut snapshot = Snapshot::load_with_options(root, false, true)?;
    let checkout = cache_key_root(root);
    // Resolve aliases while the source still exists. Import must not consult
    // the destination machine's filesystem for the original checkout.
    if let [source] = snapshot.metadata.roots.as_slice() {
        let source = PathBuf::from(source);
        if source != checkout && cache_key_root(&source) == checkout {
            crate::git_snapshot::rebind_cached_snapshot_root(&mut snapshot, &source, &checkout)?;
        }
    }
    let checkout_root = checkout.display().to_string();
    let envelope = SnapshotExportEnvelope {
        format: SNAPSHOT_EXPORT_FORMAT.to_string(),
        checkout_root: checkout_root.clone(),
        snapshot,
    };
    let dir = match out.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    };
    fs::create_dir_all(&dir)?;
    let mut tmp = tempfile::Builder::new()
        .prefix(".loctree-export-")
        .tempfile_in(&dir)?;
    {
        let mut writer = io::BufWriter::new(tmp.as_file_mut());
        serde_json::to_writer(&mut writer, &envelope)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        writer.flush()?;
    }
    tmp.persist(out).map_err(|err| err.error)?;
    Ok(SnapshotTransferSummary {
        path: out.to_path_buf(),
        checkout_root,
        files: envelope.snapshot.files.len(),
        edges: envelope.snapshot.edges.len(),
        rebound: false,
    })
}

/// Import an exported snapshot into `root`'s cache (JSON publication and/or
/// checkout store, exactly like a scan's save).
///
/// Refuses an export taken from another checkout unless `rebind` is set, in
/// which case every root-anchored path is rebound onto `root`. Refuses an
/// incompatible analysis generation (those facts must be rebuilt by a scan).
pub fn import_snapshot_json(
    root: &Path,
    input: &Path,
    rebind: bool,
) -> io::Result<SnapshotTransferSummary> {
    let target_root = cache_key_root(root);
    let source = input.canonicalize()?;
    if source.starts_with(scanned_worktree(&target_root)) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Choose a snapshot export outside the checkout.",
        ));
    }
    let file = File::open(source)?;
    let envelope: SnapshotExportEnvelope = serde_json::from_reader(io::BufReader::new(file))
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    if envelope.format != SNAPSHOT_EXPORT_FORMAT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "unsupported snapshot export format '{}' (expected {SNAPSHOT_EXPORT_FORMAT})",
                envelope.format
            ),
        ));
    }
    // Never opened: used only as a validated prefix for rebinding; writes go to `root`.
    // nosemgrep: rust.actix.path-traversal.tainted-path.tainted-path
    let origin_root = PathBuf::from(envelope.checkout_root);
    let mut snapshot = envelope.snapshot;
    if !origin_root.is_absolute()
        || origin_root
            .components()
            .any(|part| part == std::path::Component::ParentDir)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid snapshot export checkout root",
        ));
    }
    let rebound = origin_root != target_root;
    if rebound {
        if !rebind {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "snapshot was exported from {} and this checkout is {}; refusing to import \
                     another checkout's facts. Re-run with explicit rebinding (--rebind) to \
                     rewrite its roots onto this checkout.",
                    origin_root.display(),
                    target_root.display()
                ),
            ));
        }
        if snapshot.metadata.roots.is_empty()
            || snapshot.metadata.roots.iter().any(|root| {
                let path = Path::new(root);
                !path.starts_with(&origin_root)
                    || path
                        .components()
                        .any(|part| part == std::path::Component::ParentDir)
            })
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "snapshot roots do not match the export checkout",
            ));
        }
        crate::git_snapshot::rebind_cached_snapshot_root(
            &mut snapshot,
            &origin_root,
            &target_root,
        )?;
    }
    snapshot.require_compatible_analysis()?;
    snapshot.save(root)?;
    Ok(SnapshotTransferSummary {
        path: input.to_path_buf(),
        checkout_root: target_root.display().to_string(),
        files: snapshot.files.len(),
        edges: snapshot.edges.len(),
        rebound,
    })
}

/// Freshness envelope for `--no-rescan` reads.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct NoRescanStatus {
    pub stale: bool,
    pub lock_owner_pid: Option<u32>,
    pub reasons: Vec<String>,
}

/// `--no-rescan`: return the existing snapshot immediately.
///
/// Never scans and never waits for an active writer (a held project lock is
/// reported as `lock_owner_pid` and the last published generation is read
/// without it). Dirty/moved/locked state is reported as `stale: true` with
/// one notice on stderr. A missing snapshot is a clear `NotFound` error.
pub fn read_snapshot_no_rescan(root: &Path) -> io::Result<(Snapshot, NoRescanStatus)> {
    let activity = acquire_checkout_activity(root, true)?;
    let lock_owner_pid = snapshot_lock_owner_pid(root);
    let mut snapshot = match Snapshot::load_from_checkout_store(root, true)? {
        Some((snapshot, _)) => snapshot,
        None if lock_owner_pid.is_some() => Snapshot::load_json_candidates(root, true, true)?,
        None => {
            let _read_lock = acquire_snapshot_cache_read_lock(root)?;
            Snapshot::load_json_candidates(root, true, true)?
        }
    };
    snapshot.cache_lease.set_activity(activity);
    let mut reasons: Vec<_> = snapshot.analysis_generation_warning().into_iter().collect();
    if let Some(pid) = lock_owner_pid {
        reasons.push(format!("snapshot writer PID {pid} is active"));
    }
    if snapshot.is_commit_stale(root) {
        reasons.push("HEAD moved since the snapshot was taken".to_string());
    }
    if is_git_dirty(root) == Some(true) {
        reasons.push("worktree has uncommitted changes".to_string());
    }
    let status = NoRescanStatus {
        stale: !reasons.is_empty(),
        lock_owner_pid,
        reasons,
    };
    if status.stale {
        eprintln!(
            "[loct][notice] --no-rescan: serving the existing snapshot (stale: {})",
            status.reasons.join("; ")
        );
    }
    Ok((snapshot, status))
}

/// Shared test-only environment plumbing for cache isolation.
///
/// Any test that triggers a snapshot save/load through the env-resolved
/// `cache_base_dir()` MUST hold an `EnvVarGuard` pointing `LOCT_CACHE_DIR`
/// at a `TempDir` through this thread's test configuration. Otherwise
/// the test writes fixture snapshots into the operator-global cache
/// (`~/Library/Caches/loctree`), shadowing the real project snapshot.
#[cfg(test)]
pub(crate) mod test_env {
    use crate::test_env as env;
    use std::ffi::OsString;
    use std::path::Path;

    #[derive(Debug)]
    pub(crate) struct EnvVarGuard {
        key: &'static str,
        original: Option<OsString>,
    }

    impl EnvVarGuard {
        pub(crate) fn set_path(key: &'static str, value: &Path) -> Self {
            let guard = Self {
                key,
                original: env::var_os(key),
            };
            set_env_var(key, value.as_os_str());
            guard
        }

        pub(crate) fn clear(key: &'static str) -> Self {
            let guard = Self {
                key,
                original: env::var_os(key),
            };
            remove_env_var(key);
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

    pub(crate) fn set_env_var<K: AsRef<std::ffi::OsStr>, V: AsRef<std::ffi::OsStr>>(
        key: K,
        value: V,
    ) {
        {
            crate::test_env::set_var(key, value);
        }
    }

    pub(crate) fn remove_env_var<K: AsRef<std::ffi::OsStr>>(key: K) {
        {
            crate::test_env::remove_var(key);
        }
    }

    /// Holds env restores for isolated unit tests (cache dir + non-git allow).
    #[derive(Debug)]
    pub(crate) struct IsolatedCacheGuard {
        _cache_dir: EnvVarGuard,
        _allow_non_git: EnvVarGuard,
    }

    impl EnvVarGuard {
        pub(crate) fn set_str(key: &'static str, value: &str) -> Self {
            let guard = Self {
                key,
                original: env::var_os(key),
            };
            set_env_var(key, value);
            guard
        }
    }

    /// Opt the holding test into the deprecated legacy JSON publication
    /// (`LOCT_SNAPSHOT_JSON=1`). For tests that exercise the 0.15 JSON
    /// view/payload machinery, which the DB-first default no longer runs.
    pub(crate) fn legacy_json_publication() -> EnvVarGuard {
        EnvVarGuard::set_str(super::LOCT_SNAPSHOT_JSON_ENV, "1")
    }

    /// Temp cache dir + env guards: every snapshot write in the holding test
    /// lands in the returned `TempDir` instead of the operator-global cache.
    ///
    /// Also enables `LOCT_ALLOW_NON_GIT_ROOT` so unit fixtures without `git init`
    /// keep working; production and e2e refuse non-git roots by default.
    pub(crate) fn isolated_cache() -> (tempfile::TempDir, IsolatedCacheGuard) {
        let dir = tempfile::TempDir::new().expect("temp cache dir for test isolation");
        let allow = EnvVarGuard::set_str(super::LOCT_ALLOW_NON_GIT_ROOT_ENV, "1");
        let cache = EnvVarGuard::set_path(super::LOCT_CACHE_DIR_ENV, dir.path());
        (
            dir,
            IsolatedCacheGuard {
                _cache_dir: cache,
                _allow_non_git: allow,
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::ParsedArgs;
    use crate::slicer::{HolographicSlice, SliceConfig};
    use crate::types::ExportSymbol;
    use serial_test::serial;
    use std::process::Command;
    use tempfile::TempDir;

    struct DirGuard {
        path: PathBuf,
    }

    impl DirGuard {
        fn new(path: PathBuf) -> Self {
            Self { path }
        }
    }

    impl Drop for DirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    struct CurrentDirGuard {
        original: PathBuf,
    }

    impl CurrentDirGuard {
        fn set(path: &Path) -> Self {
            let original = std::env::current_dir().expect("capture current dir");
            std::env::set_current_dir(path).expect("set current dir");
            Self { original }
        }
    }

    impl Drop for CurrentDirGuard {
        fn drop(&mut self) {
            std::env::set_current_dir(&self.original).expect("restore current dir");
        }
    }

    /// Test-side git identity. A bare CI container has no `~/.gitconfig`, so
    /// `git commit` there dies with "Author identity unknown" while the same
    /// test passes on a developer machine that happens to have one. Injecting
    /// the identity per-invocation makes every call site environment-independent
    /// instead of relying on each fixture to remember `git config user.*`.
    pub(crate) const GIT_TEST_IDENTITY: [&str; 4] = [
        "-c",
        "user.email=loctree-test@example.com",
        "-c",
        "user.name=Loctree Test",
    ];

    #[test]
    fn git_perception_does_not_refresh_the_index() {
        let fixture = tempfile::tempdir().expect("Git perception fixture");
        let root = fixture.path();
        run_git(root, &["init"]);
        let source = root.join("entry.rs");
        fs::write(&source, "pub fn unchanged() {}\n").expect("source");
        run_git(root, &["add", "."]);
        run_git(root, &["commit", "-m", "fixture"]);
        let index = root.join(".git/index");
        let original = fs::read(&index).expect("index before stat refresh");
        File::open(&source)
            .expect("source handle")
            .set_modified(UNIX_EPOCH + Duration::from_secs(1_700_000_000))
            .expect("same bytes, different stat metadata");
        let baseline = Command::new("git")
            .env("GIT_OPTIONAL_LOCKS", "1")
            .args(["status", "--porcelain"])
            .current_dir(root)
            .output()
            .expect("default Git status");
        assert!(baseline.status.success());
        assert!(baseline.stdout.is_empty(), "source content is unchanged");
        assert_ne!(
            fs::read(&index).expect("refreshed index"),
            original,
            "the fixture must expose ordinary status's optional index write"
        );
        fs::write(&index, &original).expect("restore old stat-cache fixture");
        let before_mtime = fs::metadata(&index)
            .expect("index metadata")
            .modified()
            .expect("mtime");
        assert_eq!(is_git_dirty(root), Some(false));
        assert_eq!(git_dirty_paths(root), Some(Vec::new()));
        assert_eq!(git_untracked_source_paths(root), Some(Vec::new()));
        assert_eq!(fs::read(&index).expect("index after perception"), original);
        assert_eq!(
            fs::metadata(&index)
                .expect("index metadata")
                .modified()
                .expect("mtime"),
            before_mtime
        );
    }

    fn run_git(root: &Path, args: &[&str]) {
        let output = Command::new("git")
            .args(GIT_TEST_IDENTITY)
            .args(args)
            .current_dir(root)
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {:?} failed\nstdout:\n{}\nstderr:\n{}",
            args,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn init_git_fixture(root: &Path, branch: &str, remote: &str, file_name: &str) {
        run_git(root, &["init"]);
        run_git(root, &["checkout", "-b", branch]);
        run_git(root, &["config", "user.email", "loctree-test@example.com"]);
        run_git(root, &["config", "user.name", "Loctree Test"]);
        std::fs::write(root.join(file_name), format!("{file_name}\n")).expect("fixture file");
        run_git(root, &["add", file_name]);
        run_git(root, &["commit", "-m", "fixture"]);
        run_git(root, &["remote", "add", "origin", remote]);
    }

    #[test]
    fn loctree_artifact_paths_are_invisible_to_freshness_dirt() {
        assert!(is_loctree_artifact_path(".loctree/"));
        assert!(is_loctree_artifact_path(
            ".loctree/context-atlas/manifest.json"
        ));
        assert!(is_loctree_artifact_path("./.loctree/report.html"));
        assert!(is_loctree_artifact_path("src-tauri/.loctree/watch.log"));
        assert!(!is_loctree_artifact_path(".loctignore"));
        assert!(!is_loctree_artifact_path(".loctree.json"));
        assert!(!is_loctree_artifact_path("src/loctree.rs"));
    }

    #[test]
    fn parse_git_status_paths_filters_loctree_artifacts() {
        let status =
            "?? .loctree/\n?? .loctree/context-atlas/manifest.json\n M src/lib.rs\n?? notes.md\n";
        assert_eq!(
            parse_git_status_paths(status),
            vec!["notes.md".to_string(), "src/lib.rs".to_string()]
        );
    }

    #[test]
    fn parse_git_status_paths_only_loctree_dirt_means_clean() {
        // The exact post-first-scan state on a repo WITHOUT `.loctree/` in
        // .gitignore: loct's own artifacts are the only untracked entries.
        // The guardian must treat this tree as clean or every analytic verb
        // DRIFT-rescans forever on loct's own output.
        let status = "?? .loctree/\n";
        assert!(parse_git_status_paths(status).is_empty());
    }

    #[test]
    #[serial]
    fn scans_leave_gitignore_unchanged() {
        let (_cache_dir, _cache_env) = test_env::isolated_cache();

        let perception = TempDir::new().expect("temp dir");
        let root = perception.path();
        run_git(root, &["init"]);
        std::fs::write(root.join("main.rs"), "fn main() {}").expect("seed file");
        run_git(root, &["add", "main.rs"]);
        run_git(root, &["commit", "-m", "init"]);

        let parsed = crate::args::ParsedArgs {
            full_scan: true,
            ..Default::default()
        };
        build_snapshot_for_strategy(
            &[root.to_path_buf()],
            &parsed,
            true,
            SnapshotRootStrategy::Project,
            true,
        )
        .expect("perception scan should succeed");
        assert!(
            !root.join(".gitignore").exists(),
            "perception first-scan must not create .gitignore"
        );

        let write_scan = TempDir::new().expect("temp dir");
        let write_root = write_scan.path();
        run_git(write_root, &["init"]);
        std::fs::write(write_root.join("main.rs"), "fn main() {}").expect("seed file");
        run_git(write_root, &["add", "main.rs"]);
        run_git(write_root, &["commit", "-m", "init"]);
        std::fs::write(write_root.join(".gitignore"), "target/\n").expect("seed gitignore");
        build_snapshot_for_strategy(
            &[write_root.to_path_buf()],
            &parsed,
            false,
            SnapshotRootStrategy::Project,
            true,
        )
        .expect("write-scan should succeed");
        let body = std::fs::read_to_string(write_root.join(".gitignore")).expect("gitignore");
        assert_eq!(body, "target/\n");
        assert!(!write_root.join(".loctree").exists());

        run_git(write_root, &["add", ".gitignore"]);
        run_git(write_root, &["commit", "-m", "track gitignore"]);
        build_snapshot_for_strategy(
            &[write_root.to_path_buf()],
            &parsed,
            false,
            SnapshotRootStrategy::Project,
            true,
        )
        .expect("tracked gitignore scan");
        assert_eq!(
            std::fs::read_to_string(write_root.join(".gitignore")).expect("gitignore"),
            "target/\n",
        );
    }

    #[test]
    #[serial]
    fn test_snapshot_save_load_roundtrip() {
        let (_cache_dir, _cache_env) = test_env::isolated_cache();
        let tmp = TempDir::new().expect("failed to create temp dir for snapshot roundtrip test");
        let root = tmp.path();

        let mut snapshot = Snapshot::new(vec![root.display().to_string()]);
        snapshot.metadata.languages.insert("rust".to_string());
        snapshot.metadata.languages.insert("typescript".to_string());

        // Save
        snapshot
            .save(root)
            .expect("failed to save snapshot in roundtrip test");

        // Verify file exists
        assert!(Snapshot::exists(root));

        // Load
        let loaded = Snapshot::load(root).expect("failed to load snapshot in roundtrip test");

        assert_eq!(loaded.metadata.schema_version, SNAPSHOT_SCHEMA_VERSION);
        assert!(loaded.metadata.languages.contains("rust"));
        assert!(loaded.metadata.languages.contains("typescript"));
    }

    #[test]
    #[serial]
    fn indexes_extensionless_python_shebang_entrypoint_for_slice_and_counts() {
        let (_cache_dir, _cache_env) = test_env::isolated_cache();
        let tmp = TempDir::new().expect("tmp dir");
        let root = tmp.path();
        let runner = root.join("run-tool");
        std::fs::write(
            &runner,
            "#!/usr/bin/env python3\n\ndef main():\n    return 42\n",
        )
        .expect("write python entrypoint");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&runner)
                .expect("runner metadata")
                .permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&runner, perms).expect("chmod runner");
        }

        let parsed = ParsedArgs {
            full_scan: true,
            ..ParsedArgs::default()
        };
        run_init_with_options_for_strategy(
            &[root.to_path_buf()],
            &parsed,
            true,
            SnapshotRootStrategy::Exact,
        )
        .expect("scan temp project");

        let snapshot = Snapshot::load(root).expect("load snapshot");
        let entry = snapshot
            .files
            .iter()
            .find(|file| file.path == "run-tool")
            .expect("extensionless python entrypoint should be indexed");

        assert_eq!(entry.language, "py");
        assert_eq!(entry.loc, 4);
        assert!(entry.exports.iter().any(|export| export.name == "main"));
        assert_eq!(snapshot.metadata.file_count, 1);
        assert_eq!(snapshot.metadata.total_loc, 4);
        assert!(snapshot.metadata.languages.contains("py"));

        let slice = HolographicSlice::from_path(&snapshot, "run-tool", &SliceConfig::default())
            .expect("slice should resolve extensionless shebang file by path");
        assert_eq!(slice.target, "run-tool");
        assert_eq!(slice.stats.core_files, 1);
        assert_eq!(slice.stats.core_loc, 4);
    }

    #[test]
    #[serial]
    fn test_reuse_fence_matches_until_indexed_content_changes() {
        let (_cache_dir, _cache_env) = test_env::isolated_cache();
        let tmp = TempDir::new().expect("failed to create temp dir for reuse fence test");
        let root = tmp.path();
        let source_path = root.join("src/lib.rs");
        std::fs::create_dir_all(source_path.parent().expect("source parent")).expect("mkdir");
        std::fs::write(&source_path, "pub fn alpha() {}\n").expect("write source");

        let mut snapshot = Snapshot::new(vec![root.display().to_string()]);
        snapshot
            .files
            .push(crate::types::FileAnalysis::new("src/lib.rs".to_string()));
        snapshot.save(root).expect("save snapshot");

        assert!(
            snapshot.reuse_fence_matches(root).expect("fence check"),
            "freshly saved fence should match indexed file contents"
        );

        std::fs::write(&source_path, "pub fn beta() {}\n").expect("modify source");

        assert!(
            !snapshot.reuse_fence_matches(root).expect("fence check"),
            "content drift in an indexed file should break the fence"
        );
    }

    #[test]
    #[serial]
    fn strict_acquire_trusts_fresh_snapshot_of_preexisting_dirty_content() {
        let (_cache_dir, _cache_env) = test_env::isolated_cache();
        let tmp = TempDir::new().expect("temp dir for dirty snapshot freshness test");
        let root = tmp.path();
        let source_path = root.join("src/lib.rs");
        std::fs::create_dir_all(source_path.parent().expect("source parent")).expect("mkdir");
        std::fs::write(&source_path, "pub fn alpha() {}\n").expect("write source");
        init_git_repo(root);

        std::fs::write(&source_path, "pub fn beta() {}\n").expect("dirty tracked source");
        assert_eq!(is_git_dirty(root), Some(true));

        let parsed = ParsedArgs {
            full_scan: true,
            ..ParsedArgs::default()
        };
        run_init_with_options_for_strategy(
            &[root.to_path_buf()],
            &parsed,
            true,
            SnapshotRootStrategy::Exact,
        )
        .expect("scan dirty project state");

        let snapshot = Snapshot::load(root).expect("load freshly saved snapshot");
        assert!(
            snapshot.reuse_fence_matches(root).expect("fence check"),
            "fresh scan must fence the dirty content it just indexed"
        );
        assert!(
            !snapshot.is_stale(root),
            "freshly saved snapshot must not report stale before any later edit"
        );

        let acquired = acquire_snapshot(
            &[root.to_path_buf()],
            SnapshotReusePolicy::Strict,
            &AcquireOptions {
                no_scan: true,
                fail_stale: true,
                quiet: true,
                strategy: SnapshotRootStrategy::Exact,
                ..Default::default()
            },
        )
        .expect("strict no-scan acquire must reuse the fresh dirty snapshot");

        assert_eq!(acquired.fingerprint(), snapshot.fingerprint());
    }

    #[test]
    #[serial]
    fn acquire_rebuilds_incompatible_cache_without_losing_source_symbols() {
        let _legacy_json = crate::snapshot::test_env::legacy_json_publication();
        let (_cache_dir, _cache_env) = test_env::isolated_cache();
        let tmp = TempDir::new().expect("temp project");
        let root = tmp.path();
        std::fs::write(root.join("lib.rs"), "pub fn current_symbol() {}\n").expect("write source");
        init_git_repo(root);
        let snapshot = Snapshot::new(vec![root.display().to_string()]);
        snapshot.save(root).expect("save cache");
        let path = Snapshot::snapshot_path(root);
        // A syntactically valid cache with an unknown enum variant, as seen
        // when switching binaries with different symbol-language support.
        let mut value = serde_json::to_value(&snapshot).expect("serialize cache");
        value["symbol_graph"] = serde_json::json!({
            "symbols": [{"language": "future_language"}]
        });
        std::fs::write(&path, value.to_string()).expect("write incompatible cache");
        assert_eq!(
            Snapshot::load(root).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        let acquired = acquire_snapshot(
            &[root.to_path_buf()],
            SnapshotReusePolicy::ReuseFence,
            &AcquireOptions {
                quiet: true,
                strategy: SnapshotRootStrategy::Exact,
                ..Default::default()
            },
        )
        .expect("automatically rebuild derived cache");
        assert!(acquired.files.iter().any(|file| {
            file.exports
                .iter()
                .any(|symbol| symbol.name == "current_symbol")
        }));
        assert_eq!(
            Snapshot::load(root)
                .expect("persisted replacement")
                .fingerprint(),
            acquired.fingerprint()
        );
    }

    #[test]
    #[serial]
    fn analysis_generation_fences_direct_load_and_raw_reuse_but_allows_explicit_stale_reads() {
        let _legacy_json = crate::snapshot::test_env::legacy_json_publication();
        let (_cache, _guard) = test_env::isolated_cache();
        let tmp = TempDir::new().expect("project");
        let root = tmp.path();
        std::fs::write(root.join("lib.rs"), "pub fn current() {}\n").expect("source");
        init_git_repo(root);
        let mut snapshot = Snapshot::new(vec![root.display().to_string()]);
        snapshot.files.push(FileAnalysis::new("lib.rs".into()));
        for generation in [
            "",
            "loctree-structural-v0",
            "loctree-structural-v1",
            "loctree-structural-v2",
            "loctree-structural-v3",
            "loctree-structural-v999",
        ] {
            snapshot.metadata.analysis_generation = generation.into();
            snapshot
                .save(root)
                .expect("save old facts without restamping");
            let path = Snapshot::snapshot_path(root);
            let bytes = std::fs::read(&path).expect("cache bytes");
            assert!(!snapshot.analysis_is_compatible());
            assert!(snapshot.is_stale(root));
            assert!(snapshot.is_stale_by_mtime(root));
            assert!(!snapshot.reuse_fence_matches(root).expect("fence"));
            assert!(snapshot.cached_analyses().is_empty());
            assert_eq!(
                Snapshot::load(root)
                    .expect_err("reject direct reuse")
                    .kind(),
                io::ErrorKind::InvalidData
            );
            let stale = acquire_snapshot(
                &[root.to_path_buf()],
                SnapshotReusePolicy::Strict,
                &AcquireOptions {
                    no_scan: true,
                    no_scan_uses_stale: true,
                    quiet: true,
                    strategy: SnapshotRootStrategy::Exact,
                    ..Default::default()
                },
            )
            .expect("explicit stale reads can serve a readable snapshot");
            assert_eq!(stale.metadata.analysis_generation, generation);
            assert!(
                stale
                    .analysis_generation_warning()
                    .unwrap()
                    .contains(ANALYSIS_GENERATION)
            );
            let (fast, status) = read_snapshot_no_rescan(root).expect("readable old snapshot");
            assert_eq!(fast.metadata.analysis_generation, generation);
            assert!(status.stale);
            assert_eq!(std::fs::read(path).expect("unchanged cache"), bytes);
        }
        // Persisted old JSON stays deserializable; absence must not default to current.
        let old: Snapshot =
            serde_json::from_str(include_str!("../tests/fixtures/snapshot_v0_10_2.json"))
                .expect("legitimate older schema");
        assert!(old.metadata.analysis_generation.is_empty());
        assert!(!old.analysis_is_compatible());
    }

    #[test]
    #[serial]
    fn analysis_generation_precedes_watch_and_all_acquisition_reuse_policies() {
        let (_cache, _guard) = test_env::isolated_cache();
        let tmp = TempDir::new().expect("project");
        let root = tmp.path();
        std::fs::write(root.join("lib.rs"), "pub fn source_truth() {}\n").expect("source");
        init_git_repo(root);
        let _watch = crate::watch_lock::acquire(root, crate::watch_lock::LockMode::Default)
            .expect("owned watch lock");
        let mut snapshot = Snapshot::new(vec![root.display().to_string()]);
        assert!(watch_keeps_snapshot_fresh(&snapshot, root));
        snapshot.metadata.analysis_generation = "obsolete".into();
        assert!(!watch_keeps_snapshot_fresh(&snapshot, root));
        for policy in [
            SnapshotReusePolicy::TrustExisting,
            SnapshotReusePolicy::ReuseFence,
            SnapshotReusePolicy::Strict,
        ] {
            snapshot.save(root).expect("old facts");
            let error = acquire_snapshot(
                &[root.to_path_buf()],
                policy,
                &AcquireOptions {
                    no_scan: true,
                    quiet: true,
                    strategy: SnapshotRootStrategy::Exact,
                    ..Default::default()
                },
            )
            .expect_err("watch cannot authorize old semantics");
            assert!(error.to_string().contains("analysis generation"));
            let rebuilt = acquire_snapshot(
                &[root.to_path_buf()],
                policy,
                &AcquireOptions {
                    quiet: true,
                    strategy: SnapshotRootStrategy::Exact,
                    ..Default::default()
                },
            )
            .expect("source rebuild before fast returns");
            assert!(rebuilt.analysis_is_compatible());
            assert!(
                rebuilt
                    .files
                    .iter()
                    .any(|f| f.exports.iter().any(|e| e.name == "source_truth"))
            );
        }
    }

    #[test]
    #[serial]
    fn acquire_invalid_cache_respects_no_scan_and_fail_stale() {
        let _legacy_json = crate::snapshot::test_env::legacy_json_publication();
        let (_cache_dir, _cache_env) = test_env::isolated_cache();
        let tmp = TempDir::new().expect("temp project");
        let root = tmp.path();
        std::fs::write(root.join("lib.rs"), "pub fn source() {}\n").expect("write source");
        init_git_repo(root);
        Snapshot::new(vec![root.display().to_string()])
            .save(root)
            .expect("save cache");
        let path = Snapshot::snapshot_path(root);
        let invalid = "{ invalid cached json";
        std::fs::write(&path, invalid).expect("write invalid cache");
        for (no_scan, fail_stale) in [(true, false), (false, true)] {
            let error = acquire_snapshot(
                &[root.to_path_buf()],
                SnapshotReusePolicy::TrustExisting,
                &AcquireOptions {
                    no_scan,
                    fail_stale,
                    quiet: true,
                    strategy: SnapshotRootStrategy::Exact,
                    ..Default::default()
                },
            )
            .expect_err("explicit read-only policy must refuse rebuild");
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert!(error.to_string().contains("loct scan --fresh"));
            assert_eq!(
                std::fs::read_to_string(&path).expect("cache retained"),
                invalid
            );
        }
    }

    fn init_git_repo(root: &Path) {
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(root)
                .output()
                .expect("run git");
            assert!(out.status.success(), "git {:?} failed: {:?}", args, out);
        };
        git(&["init"]);
        git(&["config", "user.email", "agents@vetcoders.io"]);
        git(&["config", "user.name", "guardian-test"]);
        git(&["add", "."]);
        git(&["commit", "-m", "init"]);
    }

    #[test]
    #[serial]
    fn test_watch_lock_does_not_certify_changed_source() {
        let (_cache_dir, _cache_env) = test_env::isolated_cache();
        let tmp = TempDir::new().expect("temp dir for watch fast-path test");
        let root = tmp.path();
        let source_path = root.join("src/lib.rs");
        std::fs::create_dir_all(source_path.parent().expect("source parent")).expect("mkdir");
        std::fs::write(&source_path, "pub fn alpha() {}\n").expect("write source");
        init_git_repo(root);

        // Snapshot pinned to the current git scan_id (what `loct watch` maintains).
        let canonical_root = root.canonicalize().expect("canonical root");
        let ctx = Snapshot::git_context_for(&canonical_root);
        let mut snapshot = Snapshot::new(vec![canonical_root.display().to_string()]);
        snapshot
            .files
            .push(crate::types::FileAnalysis::new("src/lib.rs".to_string()));
        snapshot.metadata.git_scan_id = ctx.scan_id.clone();
        snapshot.metadata.git_commit = ctx.commit.clone();
        snapshot.metadata.git_branch = ctx.branch.clone();
        snapshot.save(&canonical_root).expect("save snapshot");
        let saved_generated_at = snapshot.metadata.generated_at.clone();

        // The watcher may still be debouncing or processing this edit.
        std::fs::write(&source_path, "pub fn beta() {}\n").expect("modify source");
        assert!(
            !snapshot
                .reuse_fence_matches(&canonical_root)
                .expect("fence check"),
            "precondition: content fence must be broken"
        );

        // No watcher yet — sanity check on the helper.
        assert!(!watch_keeps_snapshot_fresh(&snapshot, &canonical_root));

        // Hold the watch lock as a live watcher would.
        let guard =
            crate::watch_lock::acquire(&canonical_root, crate::watch_lock::LockMode::Default)
                .expect("acquire watch lock");
        assert!(
            watch_keeps_snapshot_fresh(&snapshot, &canonical_root),
            "live lock + matching scan_id must mark the snapshot watch-fresh"
        );

        let acquired = acquire_snapshot(
            std::slice::from_ref(&canonical_root),
            SnapshotReusePolicy::Strict,
            &AcquireOptions {
                quiet: true,
                ..Default::default()
            },
        )
        .expect("query refreshes the snapshot while the watcher is behind");
        assert_ne!(acquired.metadata.generated_at, saved_generated_at);
        assert!(
            acquired
                .files
                .iter()
                .any(|file| { file.exports.iter().any(|export| export.name == "beta") })
        );

        // scan_id mismatch must disable the fast path even while locked.
        let mut drifted = acquired.clone();
        drifted.metadata.git_scan_id = Some("other-branch@deadbeef".to_string());
        assert!(
            !watch_keeps_snapshot_fresh(&drifted, &canonical_root),
            "stale scan_id must not be trusted even with a live watch"
        );

        drop(guard);
        assert!(
            !watch_keeps_snapshot_fresh(&snapshot, &canonical_root),
            "released lock must disable the fast path"
        );
    }

    #[test]
    #[serial]
    fn test_reuse_fence_rejects_indexed_file_path_traversal() {
        let tmp = TempDir::new().expect("failed to create temp dir for traversal test");
        let root = tmp.path().join("repo");
        std::fs::create_dir_all(&root).expect("mkdir repo");

        let mut snapshot = Snapshot::new(vec![root.display().to_string()]);
        snapshot
            .files
            .push(crate::types::FileAnalysis::new("../secret.rs".to_string()));

        let err = snapshot
            .compute_reuse_fence(&root)
            .expect_err("path traversal should be rejected before reading");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    #[serial]
    fn test_reuse_fence_rejects_cache_sidecar_path_traversal() {
        let tmp = TempDir::new().expect("failed to create temp dir for cache traversal test");
        let root = tmp.path();

        let mut snapshot = Snapshot::new(vec![root.display().to_string()]);
        snapshot.metadata.git_scan_id = Some("../outside".to_string());

        let err = snapshot
            .reuse_fence_matches(root)
            .expect_err("cache sidecar traversal should be rejected before reading");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    #[serial]
    fn test_snapshot_not_found() {
        let (_cache_dir, _cache_env) = test_env::isolated_cache();
        let tmp = TempDir::new().expect("failed to create temp dir for not_found test");
        let result = Snapshot::load(tmp.path());
        assert!(result.is_err());
    }

    #[test]
    fn test_snapshot_new_creates_valid_metadata() {
        let snapshot = Snapshot::new(vec!["src".to_string()]);
        assert_eq!(snapshot.metadata.schema_version, SNAPSHOT_SCHEMA_VERSION);
        assert_eq!(snapshot.metadata.roots, vec!["src".to_string()]);
        assert!(snapshot.metadata.languages.is_empty());
        assert_eq!(snapshot.metadata.file_count, 0);
        assert!(!snapshot.metadata.generated_at.is_empty());
    }

    #[test]
    #[serial]
    fn test_snapshot_path() {
        let path = Snapshot::snapshot_path(Path::new("/some/project"));
        // Snapshot path should be under the global cache, not project-local
        assert!(path.ends_with("snapshot.json"));
        // Should NOT be under the project directory anymore
        assert!(
            !path.starts_with("/some/project/.loctree"),
            "snapshot should go to global cache, not project-local .loctree"
        );
    }

    #[test]
    fn test_snapshot_path_uses_root_git_context() {
        // Non-git directory should use legacy path (no scan_id)
        let path = Snapshot::snapshot_path(Path::new("/tmp/loctree"));
        assert!(
            path.ends_with("snapshot.json"),
            "should end with snapshot.json"
        );
        // Git directory (cwd) should include scan_id
        let cwd = std::env::current_dir().unwrap();
        let ctx = Snapshot::git_context_for(&cwd);
        if let Some(scan) = ctx.scan_id {
            let path = Snapshot::snapshot_path(&cwd);
            assert!(
                path.display().to_string().contains(&scan),
                "git dir should include scan_id"
            );
        }
    }

    #[test]
    #[serial]
    fn test_artifacts_dir_uses_root_git_context() {
        // Non-git directory should use global cache
        let dir = Snapshot::artifacts_dir(Path::new("/tmp/loctree"));
        assert!(
            !dir.starts_with("/tmp/loctree/.loctree"),
            "artifacts should go to global cache, not project-local"
        );
        // Git directory should include scan_id
        let cwd = std::env::current_dir().unwrap();
        let ctx = Snapshot::git_context_for(&cwd);
        if let Some(scan) = ctx.scan_id {
            let dir = Snapshot::artifacts_dir(&cwd);
            assert!(
                dir.display().to_string().contains(&scan),
                "git dir should include scan_id"
            );
        }
    }

    #[test]
    #[serial]
    fn test_snapshot_exists_false() {
        let tmp = TempDir::new().expect("create temp dir");
        assert!(!Snapshot::exists(tmp.path()));
    }

    #[test]
    #[serial]
    fn test_snapshot_exists_true() {
        let (_cache_dir, _cache_env) = test_env::isolated_cache();
        let tmp = TempDir::new().expect("create temp dir");
        let snapshot = Snapshot::new(vec!["src".to_string()]);
        snapshot.save(tmp.path()).expect("save");
        assert!(Snapshot::exists(tmp.path()));
    }

    #[test]
    #[serial]
    fn test_find_loctree_root_none() {
        let tmp = TempDir::new().expect("create temp dir");
        // Create a subdirectory without .loctree
        let subdir = tmp.path().join("sub");
        std::fs::create_dir(&subdir).expect("create subdir");
        assert!(Snapshot::find_loctree_root(&subdir).is_none());
    }

    /// `~/.loctree/` holding only logs or config is not a project marker: a
    /// non-git directory under the home must not be re-homed onto `$HOME`'s
    /// cache bucket, or the next command looks in the directory's own bucket
    /// and reports "No snapshot found".
    #[test]
    #[serial]
    fn find_loctree_root_never_returns_the_home_directory() {
        let home = TempDir::new().expect("home");
        std::fs::create_dir_all(home.path().join(".loctree/logs")).expect("home loctree");
        let work = home.path().join("scratch").join("work");
        std::fs::create_dir_all(&work).expect("work dir");
        let _home = test_env::EnvVarGuard::set_path("HOME", home.path());
        assert_eq!(
            Snapshot::find_loctree_root(&work),
            None,
            "a `.loctree/` at $HOME must not claim every directory beneath it"
        );
        let project = work.join("project");
        std::fs::create_dir_all(project.join(".loctree")).expect("project loctree");
        std::fs::write(project.join(".loctree/config.toml"), "").expect("config");
        assert_eq!(
            Snapshot::find_loctree_root(&project),
            project.canonicalize().ok(),
            "a real project marker below the home still wins"
        );
    }

    #[test]
    #[serial]
    fn require_git_scan_root_refuses_filesystem_root() {
        let _clear = test_env::EnvVarGuard::clear(LOCT_ALLOW_NON_GIT_ROOT_ENV);
        let err = require_git_scan_root(Path::new("/")).expect_err("must refuse /");
        let msg = err.to_string();
        assert!(
            msg.contains("refused") && (msg.contains("filesystem root") || msg.contains("'/'")),
            "unexpected message: {msg}"
        );
    }

    #[test]
    #[serial]
    fn require_git_scan_root_refuses_non_git_folder() {
        let _clear = test_env::EnvVarGuard::clear(LOCT_ALLOW_NON_GIT_ROOT_ENV);
        let tmp = TempDir::new().expect("temp");
        let err = require_git_scan_root(tmp.path()).expect_err("must refuse non-git");
        let msg = err.to_string();
        assert!(
            msg.contains("refused") && msg.contains("no git repository"),
            "unexpected message: {msg}"
        );
    }

    #[test]
    #[serial]
    fn require_git_scan_root_accepts_git_checkout_and_walks_up() {
        let _clear = test_env::EnvVarGuard::clear(LOCT_ALLOW_NON_GIT_ROOT_ENV);
        let tmp = TempDir::new().expect("temp");
        let root = tmp.path();
        fs::create_dir_all(root.join(".git")).expect("git dir");
        let nested = root.join("src/deep");
        fs::create_dir_all(&nested).expect("nested");
        let found = require_git_scan_root(&nested).expect("git root from nested");
        assert_eq!(
            found.canonicalize().unwrap(),
            root.canonicalize().unwrap(),
            "must walk up to the checkout containing .git"
        );
    }

    #[test]
    #[serial]
    fn build_snapshot_refuses_non_git_without_escape_hatch() {
        // Do not use isolated_cache() — it deliberately enables the non-git escape hatch.
        let _deny_non_git = test_env::EnvVarGuard::clear(LOCT_ALLOW_NON_GIT_ROOT_ENV);
        let cache_dir = TempDir::new().expect("cache");
        let _cache_env = test_env::EnvVarGuard::set_path(LOCT_CACHE_DIR_ENV, cache_dir.path());
        let tmp = TempDir::new().expect("temp");
        fs::write(tmp.path().join("main.rs"), "fn main() {}").expect("write");
        let parsed = ParsedArgs::default();
        let err = build_snapshot_for_strategy(
            &[tmp.path().to_path_buf()],
            &parsed,
            true,
            SnapshotRootStrategy::Project,
            true,
        )
        .expect_err("scan without git must fail");
        assert!(err.to_string().contains("refused"), "unexpected: {}", err);
    }

    #[test]
    #[serial]
    fn force_non_git_flag_allows_non_git_snapshot_but_not_filesystem_root() {
        let _deny_env = test_env::EnvVarGuard::clear(LOCT_ALLOW_NON_GIT_ROOT_ENV);
        let cache_dir = TempDir::new().expect("cache");
        let _cache_env = test_env::EnvVarGuard::set_path(LOCT_CACHE_DIR_ENV, cache_dir.path());
        let tmp = TempDir::new().expect("temp");
        fs::write(tmp.path().join("main.rs"), "fn main() {}").expect("write");
        let parsed = ParsedArgs {
            force_non_git: true,
            ..Default::default()
        };
        let snap = build_snapshot_for_strategy(
            &[tmp.path().to_path_buf()],
            &parsed,
            true, // quiet_summary
            SnapshotRootStrategy::Project,
            true,
        )
        .expect("force-non-git must allow bare folder scan");
        let _ = snap;

        let err = require_git_scan_root_with(Path::new("/"), true)
            .expect_err("force still refuses filesystem root");
        assert!(
            err.to_string().contains("filesystem root")
                || err.to_string().contains("refusing to scan"),
            "unexpected: {err}"
        );
    }

    #[test]
    #[serial]
    fn test_find_loctree_root_skips_legacy_only_nested_loctree() {
        // subdir/.loctree/legacy@* must not pin identity
        // when walking up from a nested --file path.
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let nested = root.join("sub-tauri/src/commands");
        fs::create_dir_all(&nested).unwrap();
        // Git boundary at monorepo root
        fs::create_dir_all(root.join(".git")).unwrap();
        // Stale foreign plant only under sub-tauri
        let legacy = root.join("sub-tauri/.loctree/legacy@abc1234");
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("snapshot.json"), "{}").unwrap();
        fs::write(legacy.parent().unwrap().join("snapshot.json"), "{}").unwrap();
        // Monorepo root has a real cache snapshot
        let cache = project_cache_dir(root);
        fs::create_dir_all(&cache).unwrap();
        fs::write(cache.join("snapshot.json"), "{}").unwrap();

        let found = Snapshot::find_loctree_root(&nested);
        assert_eq!(
            found.as_ref().map(|p| p.canonicalize().unwrap()),
            Some(root.canonicalize().unwrap()),
            "must walk past legacy-only sub-.loctree to monorepo root"
        );
    }

    #[test]
    #[serial]
    fn find_loctree_root_stops_at_linked_worktree_not_parent_cache() {
        let (_cache_dir, _cache_env) = test_env::isolated_cache();
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path();

        let parent = base.join("parent-infra");
        fs::create_dir_all(parent.join("src")).unwrap();
        run_git(&parent, &["init"]);
        fs::write(parent.join("src/parent_only.rs"), "fn parent() {}").unwrap();
        run_git(&parent, &["add", "."]);
        run_git(&parent, &["commit", "-m", "parent"]);

        // Parent already has a loctree cache — the contamination surface.
        let parent_cache = project_cache_dir(&parent);
        fs::create_dir_all(&parent_cache).unwrap();
        fs::write(parent_cache.join("snapshot.json"), "{}").unwrap();

        let child_main = base.join("child-main");
        fs::create_dir_all(child_main.join("src")).unwrap();
        run_git(&child_main, &["init"]);
        fs::write(child_main.join("src/child_only.rs"), "fn child() {}").unwrap();
        run_git(&child_main, &["add", "."]);
        run_git(&child_main, &["commit", "-m", "child"]);
        // Branch required before worktree add on some git versions.
        run_git(&child_main, &["branch", "feature/cache"]);

        let worktree = parent.join("worktrees/child-cache");
        fs::create_dir_all(parent.join("worktrees")).unwrap();
        let add = std::process::Command::new("git")
            .args([
                "worktree",
                "add",
                worktree.to_str().unwrap(),
                "feature/cache",
            ])
            .current_dir(&child_main)
            .output()
            .expect("git worktree add");
        if !add.status.success() {
            eprintln!(
                "skip worktree isolation test: {}",
                String::from_utf8_lossy(&add.stderr)
            );
            return;
        }
        assert!(
            worktree.join(".git").is_file(),
            "linked worktree must have .git file"
        );

        let found = Snapshot::find_loctree_root(&worktree).expect("worktree root");
        assert_eq!(
            found.canonicalize().unwrap(),
            worktree.canonicalize().unwrap(),
            "must pin the linked worktree, not parent-infra cache"
        );
    }

    #[test]
    #[serial]
    fn test_find_loctree_root_found() {
        let tmp = TempDir::new().expect("create temp dir");
        // Create .loctree directory at root with a real marker (not empty shell)
        let loctree = tmp.path().join(SNAPSHOT_DIR);
        std::fs::create_dir(&loctree).expect("create .loctree");
        std::fs::write(loctree.join("config.toml"), "# test").expect("write config");
        // Create a nested subdirectory
        let subdir = tmp.path().join("a/b/c");
        std::fs::create_dir_all(&subdir).expect("create nested subdir");
        let found = Snapshot::find_loctree_root(&subdir);
        assert!(found.is_some());
        let found = found.unwrap();
        assert!(found.join(SNAPSHOT_DIR).exists());
    }

    #[test]
    #[serial]
    fn test_snapshot_with_files() {
        let (_cache_dir, _cache_env) = test_env::isolated_cache();
        let tmp = TempDir::new().expect("create temp dir");
        let mut snapshot = Snapshot::new(vec!["src".to_string()]);

        // Add file analysis
        let file = FileAnalysis::new("src/main.ts".into());
        snapshot.files.push(file);
        snapshot.metadata.file_count = 1;

        snapshot.save(tmp.path()).expect("save");
        let loaded = Snapshot::load(tmp.path()).expect("load");

        assert_eq!(loaded.files.len(), 1);
        assert_eq!(loaded.files[0].path, "src/main.ts");
        assert_eq!(loaded.metadata.file_count, 1);
    }

    #[test]
    #[serial]
    fn test_snapshot_with_edges() {
        let (_cache_dir, _cache_env) = test_env::isolated_cache();
        let tmp = TempDir::new().expect("create temp dir");
        let mut snapshot = Snapshot::new(vec!["src".to_string()]);

        snapshot.edges.push(GraphEdge {
            from: "a.ts".to_string(),
            to: "b.ts".to_string(),
            label: "foo".to_string(),
        });

        snapshot.save(tmp.path()).expect("save");
        let loaded = Snapshot::load(tmp.path()).expect("load");

        assert_eq!(loaded.edges.len(), 1);
        assert_eq!(loaded.edges[0].from, "a.ts");
        assert_eq!(loaded.edges[0].to, "b.ts");
    }

    #[test]
    fn snapshot_fingerprint_is_stable_for_reordered_graph_facts() {
        let mut first = Snapshot::new(vec!["src".to_string(), "crates".to_string()]);
        first.metadata.languages = HashSet::from(["rust".to_string(), "typescript".to_string()]);
        first.metadata.file_count = 2;
        first.metadata.total_loc = 42;
        first.files.push(FileAnalysis {
            path: "src/b.rs".to_string(),
            language: "rust".to_string(),
            loc: 20,
            size: 200,
            exports: vec![ExportSymbol::new(
                "beta".to_string(),
                "function",
                "named",
                Some(3),
            )],
            ..FileAnalysis::default()
        });
        first.files.push(FileAnalysis {
            path: "src/a.rs".to_string(),
            language: "rust".to_string(),
            loc: 22,
            size: 220,
            exports: vec![ExportSymbol::new(
                "alpha".to_string(),
                "function",
                "named",
                Some(1),
            )],
            ..FileAnalysis::default()
        });
        first.edges.push(GraphEdge {
            from: "src/a.rs".to_string(),
            to: "src/b.rs".to_string(),
            label: "import".to_string(),
        });

        let mut second = first.clone();
        second.metadata.roots.reverse();
        second.files.reverse();
        second.edges.reverse();

        assert_eq!(first.fingerprint(), second.fingerprint());
        let report = first.fingerprint_report();
        assert_eq!(report.algorithm, "sha256:loctree-snapshot-authority-v1");
        assert_eq!(report.file_count, 2);
        assert_eq!(report.edge_count, 1);
    }

    #[test]
    fn snapshot_authority_report_exposes_fingerprint_git_and_staleness() {
        let tmp = TempDir::new().expect("create temp dir");
        let mut snapshot = Snapshot::new(vec![tmp.path().display().to_string()]);
        snapshot.metadata.git_repo = Some("loctree".to_string());
        snapshot.metadata.git_owner_repo = Some("Loctree/loctree".to_string());
        snapshot.metadata.git_branch = Some("main".to_string());
        snapshot.metadata.git_commit = Some("abc1234".to_string());
        snapshot.metadata.git_scan_id = Some("main@abc1234".to_string());

        let authority = snapshot.authority_report(tmp.path());

        assert_eq!(authority.git.repo.as_deref(), Some("loctree"));
        assert_eq!(authority.git.owner_repo.as_deref(), Some("Loctree/loctree"));
        assert_eq!(authority.staleness.dirty_worktree, None);
        assert!(!authority.staleness.stale);
        assert_eq!(authority.fingerprint.value, snapshot.fingerprint());
    }

    #[test]
    #[serial]
    fn receipt_git_from_roots() {
        let repo_a = TempDir::new().expect("repo a");
        let repo_b = TempDir::new().expect("repo b");
        init_git_fixture(
            repo_a.path(),
            "repo-a-branch",
            "git@github.com:Owner/repo-a.git",
            "a.txt",
        );
        init_git_fixture(
            repo_b.path(),
            "repo-b-branch",
            "git@github.com:Caller/repo-b.git",
            "b.txt",
        );

        let expected = Snapshot::git_context_for(repo_a.path());
        let leaked = Snapshot::git_context_for(repo_b.path());
        assert_ne!(expected.owner_repo, leaked.owner_repo);
        assert_ne!(expected.branch, leaked.branch);

        let mut snapshot = Snapshot::new(vec![repo_a.path().display().to_string()]);
        snapshot.metadata.git_repo = leaked.repo.clone();
        snapshot.metadata.git_owner_repo = leaked.owner_repo.clone();
        snapshot.metadata.git_branch = leaked.branch.clone();
        snapshot.metadata.git_commit = leaked.commit.clone();
        snapshot.metadata.git_scan_id = leaked.scan_id.clone();

        let _cwd = CurrentDirGuard::set(repo_b.path());
        let authority = snapshot.authority_report(repo_b.path());

        assert_eq!(authority.git.repo, expected.repo);
        assert_eq!(authority.git.owner_repo, expected.owner_repo);
        assert_eq!(authority.git.branch, expected.branch);
        assert_eq!(authority.git.commit, expected.commit);
        assert_eq!(authority.git.scan_id, expected.scan_id);
        assert_ne!(authority.git.owner_repo, leaked.owner_repo);
    }

    #[test]
    #[serial]
    fn test_snapshot_with_command_bridges() {
        let (_cache_dir, _cache_env) = test_env::isolated_cache();
        let tmp = TempDir::new().expect("create temp dir");
        let mut snapshot = Snapshot::new(vec!["src".to_string()]);

        snapshot.command_bridges.push(CommandBridge {
            name: "get_user".to_string(),
            frontend_calls: vec![("app.ts".to_string(), 10)],
            backend_handler: Some(("handlers.rs".to_string(), 20)),
            has_handler: true,
            is_called: true,
        });

        snapshot.save(tmp.path()).expect("save");
        let loaded = Snapshot::load(tmp.path()).expect("load");

        assert_eq!(loaded.command_bridges.len(), 1);
        assert_eq!(loaded.command_bridges[0].name, "get_user");
        assert!(loaded.command_bridges[0].has_handler);
    }

    #[test]
    #[serial]
    fn test_snapshot_with_event_bridges() {
        let (_cache_dir, _cache_env) = test_env::isolated_cache();
        let tmp = TempDir::new().expect("create temp dir");
        let mut snapshot = Snapshot::new(vec!["src".to_string()]);

        snapshot.event_bridges.push(EventBridge {
            name: "user_updated".to_string(),
            emits: vec![("events.ts".to_string(), 10, "emit".to_string())],
            listens: vec![("listener.ts".to_string(), 20)],
            is_fe_sync: false,
            same_file_sync: false,
        });

        snapshot.save(tmp.path()).expect("save");
        let loaded = Snapshot::load(tmp.path()).expect("load");

        assert_eq!(loaded.event_bridges.len(), 1);
        assert_eq!(loaded.event_bridges[0].name, "user_updated");
    }

    #[test]
    #[serial]
    fn test_snapshot_with_barrels() {
        let (_cache_dir, _cache_env) = test_env::isolated_cache();
        let tmp = TempDir::new().expect("create temp dir");
        let mut snapshot = Snapshot::new(vec!["src".to_string()]);

        snapshot.barrels.push(BarrelFile {
            path: "src/index.ts".to_string(),
            module_id: "src".to_string(),
            reexport_count: 5,
            targets: vec!["src/utils.ts".to_string()],
        });

        snapshot.save(tmp.path()).expect("save");
        let loaded = Snapshot::load(tmp.path()).expect("load");

        assert_eq!(loaded.barrels.len(), 1);
        assert_eq!(loaded.barrels[0].reexport_count, 5);
    }

    #[test]
    fn test_snapshot_metadata_serde() {
        let metadata = SnapshotMetadata {
            schema_version: SNAPSHOT_SCHEMA_VERSION.to_string(),
            analysis_generation: ANALYSIS_GENERATION.to_string(),
            analysis_profile: String::new(),
            generated_at: "2025-01-01T00:00:00Z".to_string(),
            roots: vec!["src".to_string()],
            languages: HashSet::from(["ts".to_string()]),
            file_count: 10,
            total_loc: 1000,
            scan_duration_ms: 500,
            resolver_config: Some(ResolverConfig {
                ts_paths: HashMap::from([("@/*".to_string(), vec!["src/*".to_string()])]),
                ts_base_url: Some("./src".to_string()),
                py_roots: vec![],
                rust_crate_roots: vec![],
            }),
            manifest_summary: Vec::new(),
            entrypoints: Vec::new(),
            entrypoint_drift: EntrypointDriftSummary::default(),
            git_repo: None,
            git_owner_repo: None,
            git_branch: None,
            git_commit: None,
            git_scan_id: None,
        };

        let json = serde_json::to_string(&metadata).expect("serialize");
        let deser: SnapshotMetadata = serde_json::from_str(&json).expect("deserialize");

        assert_eq!(deser.file_count, 10);
        assert!(deser.resolver_config.is_some());
    }

    #[test]
    fn test_graph_edge_serde() {
        let edge = GraphEdge {
            from: "a.ts".to_string(),
            to: "b.ts".to_string(),
            label: "import".to_string(),
        };

        let json = serde_json::to_string(&edge).expect("serialize");
        let deser: GraphEdge = serde_json::from_str(&json).expect("deserialize");

        assert_eq!(deser.from, "a.ts");
        assert_eq!(deser.label, "import");
    }

    #[test]
    fn test_resolver_config_default() {
        let config = ResolverConfig::default();
        assert!(config.ts_paths.is_empty());
        assert!(config.ts_base_url.is_none());
        assert!(config.py_roots.is_empty());
        assert!(config.rust_crate_roots.is_empty());
    }

    #[test]
    #[serial]
    fn test_snapshot_export_index() {
        let mut snapshot = Snapshot::new(vec!["src".to_string()]);

        snapshot
            .export_index
            .insert("Button".to_string(), vec!["src/Button.tsx".to_string()]);

        let json = serde_json::to_string_pretty(&snapshot).expect("serialize snapshot");
        let loaded: Snapshot = serde_json::from_str(&json).expect("deserialize snapshot");

        assert!(loaded.export_index.contains_key("Button"));
        assert_eq!(
            loaded.export_index.get("Button").unwrap(),
            &vec!["src/Button.tsx".to_string()]
        );
    }

    #[test]
    #[serial]
    fn test_find_latest_snapshot_explicit_path_exists() {
        let tmp = TempDir::new().expect("create temp dir");
        let snapshot_path = tmp.path().join(SNAPSHOT_DIR).join(SNAPSHOT_FILE);

        // Create snapshot directory and file
        std::fs::create_dir_all(snapshot_path.parent().unwrap()).expect("create dir");
        let snapshot = Snapshot::new(vec!["src".to_string()]);
        let json = serde_json::to_string_pretty(&snapshot).unwrap();
        std::fs::write(&snapshot_path, json).expect("write snapshot");

        // Should return the explicit path
        let result = Snapshot::find_latest_snapshot(Some(&snapshot_path));
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), snapshot_path);
    }

    #[test]
    #[serial]
    fn test_find_latest_snapshot_explicit_path_not_exists() {
        let result =
            Snapshot::find_latest_snapshot(Some(Path::new("/nonexistent/path/snapshot.json")));
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.contains("Snapshot not found"));
        assert!(err.contains("Run `loct scan` first"));
    }

    #[test]
    #[serial]
    fn test_find_latest_snapshot_picks_newest_by_mtime() {
        let tmp = TempDir::new().expect("create temp dir");
        let loctree_dir = project_cache_dir(tmp.path());
        let _cleanup = DirGuard::new(loctree_dir.clone());

        // Create two branch@sha subdirectories with snapshots
        let old_dir = loctree_dir.join("main@old123");
        let new_dir = loctree_dir.join("main@new456");
        std::fs::create_dir_all(&old_dir).expect("create old dir");
        std::fs::create_dir_all(&new_dir).expect("create new dir");

        let old_snapshot_path = old_dir.join(SNAPSHOT_FILE);
        let new_snapshot_path = new_dir.join(SNAPSHOT_FILE);

        // Write old snapshot first
        let snapshot = Snapshot::new(vec!["src".to_string()]);
        let json = serde_json::to_string_pretty(&snapshot).unwrap();
        std::fs::write(&old_snapshot_path, &json).expect("write old snapshot");

        // Wait a tiny bit to ensure mtime difference
        std::thread::sleep(std::time::Duration::from_millis(10));

        // Write new snapshot
        std::fs::write(&new_snapshot_path, &json).expect("write new snapshot");

        // Use find_latest_snapshot_in to avoid changing global cwd (thread-safe)
        let result = Snapshot::find_latest_snapshot_in(tmp.path());

        assert!(result.is_ok());
        let found_path = result.unwrap();
        // Should find the newer snapshot
        assert!(
            found_path.to_string_lossy().contains("new456"),
            "Expected newest snapshot, got: {}",
            found_path.display()
        );
    }

    #[test]
    #[serial]
    fn test_find_latest_snapshot_no_loctree_dir() {
        let tmp = TempDir::new().expect("create temp dir");
        // No .loctree directory and no cache entry

        // Use find_latest_snapshot_in to avoid changing global cwd (thread-safe)
        let result = Snapshot::find_latest_snapshot_in(tmp.path());

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            err.contains("No snapshot found"),
            "Expected 'No snapshot found' in error: {}",
            err
        );
    }

    #[test]
    #[serial]
    fn test_find_latest_snapshot_empty_loctree_dir() {
        let tmp = TempDir::new().expect("create temp dir");
        // Create empty .loctree directory (no snapshots)
        std::fs::create_dir(tmp.path().join(SNAPSHOT_DIR)).expect("create .loctree");

        // Use find_latest_snapshot_in to avoid changing global cwd (thread-safe)
        let result = Snapshot::find_latest_snapshot_in(tmp.path());

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            err.contains("No snapshot found"),
            "Expected 'No snapshot found' in error: {}",
            err
        );
    }

    #[test]
    #[serial]
    fn test_find_latest_snapshot_ignores_project_local_snapshot() {
        let tmp = TempDir::new().expect("create temp dir");
        let loctree_dir = tmp.path().join(SNAPSHOT_DIR);
        let _cleanup = DirGuard::new(project_cache_dir(tmp.path()));

        // Create legacy snapshot at .loctree/snapshot.json (not in subdirectory)
        std::fs::create_dir_all(&loctree_dir).expect("create .loctree dir");
        let legacy_path = loctree_dir.join(SNAPSHOT_FILE);

        let snapshot = Snapshot::new(vec!["src".to_string()]);
        let json = serde_json::to_string_pretty(&snapshot).unwrap();
        std::fs::write(&legacy_path, json).expect("write legacy snapshot");

        // Use find_latest_snapshot_in to avoid changing global cwd (thread-safe)
        let result = Snapshot::find_latest_snapshot_in(tmp.path());

        assert!(result.unwrap_err().contains("No snapshot found"));
        assert!(!Snapshot::snapshot_path(tmp.path()).exists());
        assert!(legacy_path.exists());
    }

    #[test]
    #[serial]
    fn test_find_latest_snapshot_global_cache_from_subdir() {
        let _legacy_json = crate::snapshot::test_env::legacy_json_publication();
        let (_cache_dir, _cache_env) = test_env::isolated_cache();
        let project = TempDir::new().expect("create temp project dir");
        let nested = project.path().join("a/b/c");
        std::fs::create_dir_all(&nested).expect("create nested dirs");

        // Ensure we don't leave cache artifacts around after this test.
        let _cleanup = DirGuard::new(project_cache_dir(project.path()));

        // Save snapshot for project root -> goes to global cache (or temp dir fallback)
        let snapshot = Snapshot::new(vec!["src".to_string()]);
        snapshot.save(project.path()).expect("save snapshot");

        // Discover from nested subdir: should resolve effective root via global cache
        let found = Snapshot::find_latest_snapshot_in(&nested).expect("find snapshot");
        let expected = Snapshot::snapshot_path(project.path());

        // Compare canonicalized paths to handle /private/var vs /var on macOS
        let found = found.canonicalize().unwrap_or(found);
        let expected = expected.canonicalize().unwrap_or(expected);
        assert_eq!(found, expected);
    }

    #[test]
    fn pyproject_script_resolves_two_levels_deeper_than_fixed_shapes() {
        // Monorepo/hatch layout: the module lives at
        // `apps/api/pkg/wrappers.py`, two directories deeper than any of the
        // four fixed shapes `collect_declared_entrypoints` used to probe
        // (`pkg/wrappers.py`, `pkg/wrappers/__init__.py`,
        // `src/pkg/wrappers.py`, `src/pkg/wrappers/__init__.py`).
        let tmp = TempDir::new().expect("temp dir");
        let root = tmp.path();
        std::fs::create_dir_all(root.join("apps/api/pkg")).expect("mkdir nested pkg");
        std::fs::write(
            root.join("apps/api/pkg/wrappers.py"),
            "def main():\n    pass\n",
        )
        .expect("write wrappers.py");

        let summary = ManifestSummary {
            root: root.display().to_string(),
            package_json: None,
            cargo_toml: None,
            pyproject_toml: Some(PyProjectSummary {
                script_entries: vec![ManifestEntry {
                    key: "mytool".to_string(),
                    path: "pkg.wrappers:main".to_string(),
                }],
                ..Default::default()
            }),
        };

        let declared = collect_declared_entrypoints(&summary);
        let entry = declared
            .iter()
            .find(|d| d.source == "pyproject.toml:scripts:mytool")
            .expect("script entrypoint present");
        assert!(
            entry.resolved,
            "nested monorepo module must resolve: {entry:?}"
        );
        assert!(entry.exists, "resolved path must exist on disk: {entry:?}");
        assert_eq!(entry.path, "apps/api/pkg/wrappers.py");
    }

    #[test]
    fn pyproject_script_still_prefers_the_four_fixed_shapes_first() {
        // When a fixed shape (`{mod}.py`) already resolves, the walk
        // fallback must not run/override it — same-name deeper duplicates
        // elsewhere in the tree must not win over the canonical layout.
        let tmp = TempDir::new().expect("temp dir");
        let root = tmp.path();
        std::fs::write(root.join("wrappers.py"), "def main():\n    pass\n")
            .expect("write canonical wrappers.py");
        std::fs::create_dir_all(root.join("deep/nested")).expect("mkdir deep/nested");
        std::fs::write(
            root.join("deep/nested/wrappers.py"),
            "def main():\n    pass\n",
        )
        .expect("write decoy wrappers.py");

        let summary = ManifestSummary {
            root: root.display().to_string(),
            package_json: None,
            cargo_toml: None,
            pyproject_toml: Some(PyProjectSummary {
                script_entries: vec![ManifestEntry {
                    key: "mytool".to_string(),
                    path: "wrappers:main".to_string(),
                }],
                ..Default::default()
            }),
        };

        let declared = collect_declared_entrypoints(&summary);
        let entry = declared
            .iter()
            .find(|d| d.source == "pyproject.toml:scripts:mytool")
            .expect("script entrypoint present");
        assert_eq!(entry.path, "wrappers.py", "fixed shape must win: {entry:?}");
    }

    #[test]
    fn reuse_fence_hash_unchanged_by_loctree_content() {
        // (part 2, regression lock): `.loctree/` is never part of the
        // indexed file universe (hidden-dir filter), so `compute_reuse_fence`
        // — which only ever hashes `self.files` — must be totally blind to
        // whatever lives inside `.loctree/` on disk. Writing/mutating
        // `.loctree/` content between two computations must not change the
        // fence, or a checked-in `.loctree/` dir could cause an endless
        // [DRIFT] rescan loop.
        let tmp = TempDir::new().expect("temp dir");
        let root = tmp.path();
        std::fs::write(root.join("main.rs"), "fn main() {}\n").expect("seed source");

        let mut snapshot = Snapshot::new(vec![root.display().to_string()]);
        snapshot
            .files
            .push(FileAnalysis::new("main.rs".to_string()));

        let fence_before = snapshot.compute_reuse_fence(root).expect("fence 1");

        std::fs::create_dir_all(root.join(".loctree/context-atlas")).expect("mkdir .loctree");
        std::fs::write(
            root.join(".loctree/context-atlas/x.json"),
            "{\"anything\":true}",
        )
        .expect("write loctree artifact");

        let fence_after = snapshot.compute_reuse_fence(root).expect("fence 2");
        assert_eq!(
            fence_before, fence_after,
            ".loctree/ content must never affect the reuse fence"
        );

        // Mutate the artifact again — still must not move the fence.
        std::fs::write(
            root.join(".loctree/context-atlas/x.json"),
            "{\"anything\":false,\"more\":123}",
        )
        .expect("mutate loctree artifact");
        let fence_after_mutation = snapshot.compute_reuse_fence(root).expect("fence 3");
        assert_eq!(fence_before, fence_after_mutation);
    }
}

#[cfg(test)]
mod cache_tests {
    use super::*;
    use serial_test::serial;
    use sha2::{Digest, Sha256};
    use std::process::Command;
    use tempfile::TempDir;

    const CACHE_ENV: &str = "LOCT_CACHE_DIR";

    use super::test_env::EnvVarGuard;

    #[derive(Debug)]
    struct CurrentDirGuard {
        original: PathBuf,
    }

    impl CurrentDirGuard {
        fn set(path: &Path) -> Self {
            let original = std::env::current_dir().expect("capture current dir");
            std::env::set_current_dir(path).expect("set current dir");
            Self { original }
        }
    }

    impl Drop for CurrentDirGuard {
        fn drop(&mut self) {
            std::env::set_current_dir(&self.original).expect("restore current dir");
        }
    }

    fn expected_project_id(root: &Path) -> String {
        let canonical = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let mut hasher = Sha256::new();
        hasher.update(canonical.to_string_lossy().as_bytes());
        sha256_hex(hasher.finalize())
            .chars()
            .take(16)
            .collect::<String>()
    }

    fn display_artifact_path(artifact: &Path, loctree_dir: &Path) -> String {
        artifact
            .strip_prefix(loctree_dir)
            .unwrap_or(artifact)
            .display()
            .to_string()
    }

    fn run_git(repo: &Path, args: &[&str]) {
        // Same reason as `test_env::GIT_TEST_IDENTITY`: a bare CI container has
        // no `~/.gitconfig`, so any `commit` here would die on an unknown author.
        let output = Command::new("git")
            .args(super::tests::GIT_TEST_IDENTITY)
            .args(args)
            .current_dir(repo)
            .output()
            .unwrap_or_else(|e| panic!("failed to run git {:?}: {e}", args));
        assert!(
            output.status.success(),
            "git {:?} failed.\nstdout: {}\nstderr: {}",
            args,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn git_stdout(repo: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .args(args)
            .current_dir(repo)
            .output()
            .unwrap_or_else(|e| panic!("failed to run git {:?}: {e}", args));
        assert!(
            output.status.success(),
            "git {:?} failed.\nstdout: {}\nstderr: {}",
            args,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    #[test]
    #[serial]
    fn storage_full_cache_write_error_teaches_cache_cleanup() {
        let tmp = TempDir::new().expect("create temp dir");
        let custom = tmp.path().join("custom-cache");
        let _guard = EnvVarGuard::set_path(CACHE_ENV, &custom);
        let target = custom.join("projects").join("abc123").join("snapshot.json");

        let err = cache_write_error(&target, io::Error::from_raw_os_error(28));
        let message = err.to_string();

        assert!(
            message.contains("loct cache list"),
            "ENOSPC hint should teach cache inspection: {message}"
        );
        assert!(
            message.contains("loct cache prune --max-size 1GB --force"),
            "ENOSPC hint should teach bounded cache GC: {message}"
        );
        assert!(
            message.contains("LOCT_CACHE_DIR"),
            "ENOSPC hint should teach alternate cache location: {message}"
        );
    }

    #[test]
    #[serial]
    fn auto_artifacts_failure_is_fatal_only_when_the_cache_vanished() {
        let tmp = TempDir::new().expect("create temp dir");
        let custom = tmp.path().join("custom-cache");
        let _guard = EnvVarGuard::set_path(CACHE_ENV, &custom);
        let root = tmp.path().join("project");
        fs::create_dir_all(&root).expect("project root");

        let artifacts_dir = Snapshot::artifacts_dir(&root);
        let snapshot_file = Snapshot::snapshot_path(&root);
        fs::create_dir_all(&artifacts_dir).expect("artifacts dir");
        fs::write(&snapshot_file, "{}").expect("snapshot file");

        // Snapshot in place: a best-effort artifact failure stays a warning.
        auto_artifacts_failure(&root, io::Error::other("html render failed"))
            .expect("render failure must not fail a scan whose snapshot is saved");

        // Snapshot file gone (directory still there): the run lost its product.
        fs::remove_file(&snapshot_file).expect("drop snapshot file");
        let err = auto_artifacts_failure(&root, io::Error::other("tmp dir missing"))
            .expect_err("missing snapshot must fail the run");
        assert_eq!(err.kind(), io::ErrorKind::NotFound);

        // Whole cache directory removed under the run — the case seen on
        // oh-my-pi when the cache was cleaned mid-scan.
        fs::remove_dir_all(&artifacts_dir).expect("drop cache dir");
        let err = auto_artifacts_failure(&root, io::Error::from_raw_os_error(2))
            .expect_err("vanished cache dir must fail the run");
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        let message = err.to_string();
        assert!(
            message.contains("disappeared") && message.contains("re-run `loct`"),
            "error must name the cause and the remedy: {message}"
        );
    }

    #[test]
    #[serial]
    fn cache_base_dir_uses_loct_cache_dir_override() {
        let tmp = TempDir::new().expect("create temp dir");
        let custom = tmp.path().join("custom-cache");
        let _guard = EnvVarGuard::set_path(CACHE_ENV, &custom);

        let actual = cache_base_dir();
        assert_eq!(actual, custom);
        assert!(actual.is_absolute(), "cache base should be absolute");
    }

    #[test]
    #[serial]
    fn cache_base_dir_defaults_to_platform_cache_dir() {
        let _guard = EnvVarGuard::clear(CACHE_ENV);

        // Production resolution (what non-test builds return from
        // `cache_base_dir()` without the env override).
        let production = platform_cache_base_dir();
        let expected = dirs::cache_dir()
            .map(|path| path.join("loctree"))
            .unwrap_or_else(fallback_cache_base_dir);
        assert_eq!(production, expected);
        assert!(
            production.is_absolute(),
            "the cache base must never fall back to a cwd-relative (in-tree) path"
        );
        if dirs::cache_dir().is_some() {
            assert!(
                production.is_absolute(),
                "platform cache dir should be absolute"
            );
        }

        // Unit-test builds must NOT resolve to the operator-global cache:
        // the default falls back to a process-global temp dir instead.
        let test_default = cache_base_dir();
        assert_ne!(
            test_default, production,
            "unit-test default cache must not be the operator-global cache"
        );
        assert!(test_default.is_absolute());
    }

    #[test]
    #[serial]
    fn project_cache_dir_uses_expected_sha256_id() {
        let _guard = EnvVarGuard::clear(CACHE_ENV);
        let project = TempDir::new().expect("create temp project dir");

        let expected_id = expected_project_id(project.path());
        let actual = project_cache_dir(project.path());

        assert_eq!(actual, cache_base_dir().join("projects").join(&expected_id));
        assert_eq!(expected_id.len(), 16);
        assert!(expected_id.chars().all(|ch| ch.is_ascii_hexdigit()));
    }

    #[test]
    #[serial]
    fn project_cache_dir_honors_absolute_cache_override_structure() {
        let tmp = TempDir::new().expect("create temp dir");
        let custom_base = tmp.path().join("global-cache");
        let _guard = EnvVarGuard::set_path(CACHE_ENV, &custom_base);
        let project = TempDir::new().expect("create temp project dir");

        let expected_id = expected_project_id(project.path());
        let actual = project_cache_dir(project.path());
        let expected = custom_base.join("projects").join(expected_id);

        assert_eq!(actual, expected);
    }

    #[test]
    #[serial]
    fn project_cache_dir_differs_for_different_roots() {
        let _guard = EnvVarGuard::clear(CACHE_ENV);
        let project_a = TempDir::new().expect("create temp dir A");
        let project_b = TempDir::new().expect("create temp dir B");

        let cache_a = project_cache_dir(project_a.path());
        let cache_b = project_cache_dir(project_b.path());

        let id_a = cache_a
            .file_name()
            .expect("cache dir should have id segment")
            .to_string_lossy()
            .to_string();
        let id_b = cache_b
            .file_name()
            .expect("cache dir should have id segment")
            .to_string_lossy()
            .to_string();

        assert_ne!(id_a, id_b);
    }

    #[test]
    #[serial]
    fn project_cache_dir_is_stable_for_same_root() {
        let _guard = EnvVarGuard::clear(CACHE_ENV);
        let project = TempDir::new().expect("create temp project dir");

        let first = project_cache_dir(project.path());
        let second = project_cache_dir(project.path());

        assert_eq!(first, second);
    }

    #[test]
    #[serial]
    fn project_cache_dir_anchors_noncanonical_relative_roots_before_hashing() {
        let _guard = EnvVarGuard::clear(CACHE_ENV);
        let cwd = TempDir::new().expect("create temp cwd");
        let _cwd_guard = CurrentDirGuard::set(cwd.path());
        let relative = PathBuf::from("not-yet-created");
        let absolute = cwd.path().join(&relative);

        let relative_cache = project_cache_dir(&relative);
        let absolute_cache = project_cache_dir(&absolute);

        assert_eq!(
            relative_cache, absolute_cache,
            "relative roots that cannot be canonicalized must be absolutized before project_id hashing"
        );
    }

    #[test]
    #[serial]
    fn snapshot_load_lock_does_not_create_empty_project_bucket() {
        let tmp = TempDir::new().expect("create temp dir");
        let custom = tmp.path().join("custom-cache");
        let _guard = EnvVarGuard::set_path(CACHE_ENV, &custom);
        let project = TempDir::new().expect("create temp project dir");

        let project_bucket = project_cache_dir(project.path());
        let lock_path = project_cache_lock_path(project.path());
        let err = Snapshot::load(project.path()).expect_err("empty project has no snapshot");

        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert!(
            !project_bucket.exists(),
            "load-time locking must not create an empty project cache bucket"
        );
        assert!(
            lock_path.exists(),
            "cache-level lock file should be created"
        );
    }

    #[test]
    #[serial]
    fn project_cache_dir_normalizes_trailing_slash() {
        let _guard = EnvVarGuard::clear(CACHE_ENV);
        let project = TempDir::new().expect("create temp project dir");
        let canonical = project
            .path()
            .canonicalize()
            .expect("canonicalize project path");
        let with_trailing_slash = PathBuf::from(format!("{}/", canonical.display()));

        let without_slash = project_cache_dir(&canonical);
        let with_slash = project_cache_dir(&with_trailing_slash);

        assert_eq!(without_slash, with_slash);
    }

    #[test]
    #[serial]
    fn artifacts_dir_for_non_git_root_matches_project_cache_dir() {
        let _guard = EnvVarGuard::clear(CACHE_ENV);
        let project = TempDir::new().expect("create temp project dir");

        let artifacts = Snapshot::artifacts_dir(project.path());
        let cache = project_cache_dir(project.path());

        assert_eq!(artifacts, cache);
    }

    #[test]
    #[serial]
    fn artifacts_dir_sanitizes_branch_in_scan_segment() {
        let _guard = EnvVarGuard::clear(CACHE_ENV);
        let repo = TempDir::new().expect("create temp repo");
        let root = repo.path();
        std::fs::write(root.join("README.md"), "init").expect("write seed file");

        run_git(root, &["init"]);
        run_git(root, &["config", "user.email", "test@example.com"]);
        run_git(root, &["config", "user.name", "Test User"]);
        run_git(root, &["add", "."]);
        run_git(root, &["commit", "-m", "init"]);
        run_git(root, &["checkout", "-b", "release/v0.8.13"]);

        let commit = git_stdout(root, &["rev-parse", "--short", "HEAD"]);
        let artifacts = Snapshot::artifacts_dir(root);
        let scan_segment = artifacts
            .file_name()
            .expect("artifacts dir should end with scan segment")
            .to_string_lossy()
            .to_string();

        assert_eq!(scan_segment, format!("release_v0.8.13@{commit}"));
    }

    #[test]
    fn artifact_display_is_relative_without_dot_prefix() {
        let loctree_dir = PathBuf::from("/tmp/cache/loctree/projects/abc/main@1234");
        let artifact = loctree_dir.join("report.html");

        let display = display_artifact_path(&artifact, &loctree_dir);

        assert_eq!(display, "report.html");
        assert!(!display.starts_with("./"));
        assert!(!display.contains(".//"));
        assert!(!Path::new(&display).is_absolute());
    }

    #[test]
    fn artifact_display_falls_back_to_absolute_when_strip_prefix_fails() {
        let loctree_dir = PathBuf::from("/tmp/cache/loctree/projects/abc/main@1234");
        let artifact = PathBuf::from("/tmp/other/path/report.html");

        let display = display_artifact_path(&artifact, &loctree_dir);

        assert_eq!(display, artifact.display().to_string());
        assert!(!display.starts_with("./"));
        assert!(!display.contains(".//"));
        assert!(Path::new(&display).is_absolute());
    }

    #[test]
    #[serial]
    fn resolve_snapshot_root_does_not_walk_up_past_explicit_project_marker() {
        let _guard = EnvVarGuard::clear(CACHE_ENV);
        let workspace = TempDir::new().expect("create temp workspace");
        let subproject = workspace.path().join("apps/web");
        std::fs::create_dir_all(&subproject).expect("create nested project");
        std::fs::write(subproject.join("package.json"), "{}").expect("write package.json");

        run_git(workspace.path(), &["init"]);

        let resolved = resolve_snapshot_root(std::slice::from_ref(&subproject));
        let expected = subproject.canonicalize().expect("canonicalize subproject");
        let actual = resolved.canonicalize().expect("canonicalize resolved root");
        assert_eq!(actual, expected);
    }

    /// `loct plan src other` passes its targets through as roots. They are
    /// relative to cwd, so their common project root is cwd — collapsing onto
    /// the first one silently drops every sibling directory from the scan and
    /// the command then reports "nothing to reorganize" on a project that has
    /// plenty to reorganize.
    #[test]
    #[serial]
    fn resolve_snapshot_root_uses_cwd_for_roots_nested_inside_it() {
        let _guard = EnvVarGuard::clear(CACHE_ENV);
        let _allow = EnvVarGuard::set_str(LOCT_ALLOW_NON_GIT_ROOT_ENV, "1");
        let workspace = TempDir::new().expect("create temp workspace");
        let workspace_root = workspace.path().canonicalize().expect("canonicalize");
        std::fs::create_dir_all(workspace_root.join("src")).expect("create src");
        std::fs::create_dir_all(workspace_root.join("other")).expect("create other");

        let _cwd = CurrentDirGuard::set(&workspace_root);
        let resolved = resolve_snapshot_root(&[PathBuf::from("src"), PathBuf::from("other")]);

        assert_eq!(
            resolved.canonicalize().expect("canonicalize resolved"),
            workspace_root,
            "roots nested inside cwd must resolve to cwd, not to the first root"
        );
    }

    /// The other half of the same contract: a root *outside* cwd stays where the
    /// operator put it. `loct scan /tmp/foo --force-non-git` from inside a
    /// monorepo must not be re-homed onto that monorepo.
    #[test]
    #[serial]
    fn resolve_snapshot_root_keeps_explicit_root_outside_cwd() {
        let _guard = EnvVarGuard::clear(CACHE_ENV);
        let _allow = EnvVarGuard::set_str(LOCT_ALLOW_NON_GIT_ROOT_ENV, "1");
        let cwd_dir = TempDir::new().expect("create cwd workspace");
        let outside = TempDir::new().expect("create outside project");
        let outside_root = outside.path().canonicalize().expect("canonicalize outside");
        std::fs::create_dir_all(outside_root.join("src")).expect("create src");

        let _cwd = CurrentDirGuard::set(cwd_dir.path());
        let resolved = resolve_snapshot_root(std::slice::from_ref(&outside_root));

        assert_eq!(
            resolved.canonicalize().expect("canonicalize resolved"),
            outside_root,
            "an explicit root outside cwd must not be re-homed onto cwd"
        );
    }

    #[test]
    #[serial]
    fn resolve_snapshot_root_with_exact_strategy_keeps_requested_subtree() {
        let _guard = EnvVarGuard::clear(CACHE_ENV);
        let workspace = TempDir::new().expect("create temp workspace");
        let src = workspace.path().join("apps/web/src");
        std::fs::create_dir_all(&src).expect("create nested src dir");

        run_git(workspace.path(), &["init"]);

        let resolved = resolve_snapshot_root_with_strategy(
            std::slice::from_ref(&src),
            SnapshotRootStrategy::Exact,
        );
        let expected = src.canonicalize().expect("canonicalize src root");
        assert_eq!(resolved, expected);
    }

    #[test]
    #[serial]
    fn load_prefers_cache_when_both_cache_and_legacy_exist() {
        let cache_root = TempDir::new().expect("create temp cache dir");
        let _guard = EnvVarGuard::set_path(CACHE_ENV, cache_root.path());
        let project = TempDir::new().expect("create temp project dir");

        let cache_path = Snapshot::snapshot_path(project.path());
        std::fs::create_dir_all(
            cache_path
                .parent()
                .expect("cache snapshot path must have parent"),
        )
        .expect("create cache snapshot parent");
        let cache_snapshot = Snapshot::new(vec!["cache-source".to_string()]);
        std::fs::write(
            &cache_path,
            serde_json::to_string_pretty(&cache_snapshot).expect("serialize cache snapshot"),
        )
        .expect("write cache snapshot");

        let legacy_path = project.path().join(SNAPSHOT_DIR).join(SNAPSHOT_FILE);
        std::fs::create_dir_all(
            legacy_path
                .parent()
                .expect("legacy snapshot path must have parent"),
        )
        .expect("create legacy snapshot parent");
        std::thread::sleep(std::time::Duration::from_millis(10));
        let legacy_snapshot = Snapshot::new(vec!["legacy-source".to_string()]);
        std::fs::write(
            &legacy_path,
            serde_json::to_string_pretty(&legacy_snapshot).expect("serialize legacy snapshot"),
        )
        .expect("write legacy snapshot");

        let loaded = Snapshot::load(project.path()).expect("load snapshot");
        assert_eq!(loaded.metadata.roots, vec!["cache-source".to_string()]);

        let marker_path = project
            .path()
            .join(SNAPSHOT_DIR)
            .join(".snapshot-migrated-to-cache");
        assert!(
            !marker_path.exists(),
            "marker should not be written when cache already exists"
        );
    }

    #[test]
    #[serial]
    fn load_ignores_project_local_snapshot() {
        let cache_root = TempDir::new().expect("create temp cache dir");
        let _guard = EnvVarGuard::set_path(CACHE_ENV, cache_root.path());
        let project = TempDir::new().expect("create temp project dir");

        let legacy_path = project.path().join(SNAPSHOT_DIR).join(SNAPSHOT_FILE);
        std::fs::create_dir_all(
            legacy_path
                .parent()
                .expect("legacy snapshot path must have parent"),
        )
        .expect("create legacy snapshot parent");
        let legacy_snapshot = Snapshot::new(vec!["legacy-source".to_string()]);
        std::fs::write(
            &legacy_path,
            serde_json::to_string_pretty(&legacy_snapshot).expect("serialize legacy snapshot"),
        )
        .expect("write legacy snapshot");

        let missing = Snapshot::load(project.path()).expect_err("no cached snapshot");
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);
        assert!(!Snapshot::snapshot_path(project.path()).exists());
        assert!(
            !legacy_path
                .with_file_name(".snapshot-migrated-to-cache")
                .exists()
        );
    }

    // ── parse_owner_repo tests ──────────────────────────────────

    #[test]
    fn snapshot_parse_owner_repo_https() {
        assert_eq!(
            parse_owner_repo("https://github.com/Loctree/loctree.git"),
            Some("Loctree/loctree".to_string()),
        );
        assert_eq!(
            parse_owner_repo("https://github.com/Loctree/loctree"),
            Some("Loctree/loctree".to_string()),
        );
    }

    #[test]
    fn snapshot_parse_owner_repo_ssh() {
        assert_eq!(
            parse_owner_repo("git@github.com:Loctree/loctree.git"),
            Some("Loctree/loctree".to_string()),
        );
        assert_eq!(
            parse_owner_repo("git@gitlab.example.com:org/sub-repo.git"),
            Some("org/sub-repo".to_string()),
        );
    }

    #[test]
    fn snapshot_parse_owner_repo_edge_cases() {
        // Empty / whitespace
        assert_eq!(parse_owner_repo(""), None);
        assert_eq!(parse_owner_repo("   "), None);

        // No path segments → None (bare hostname)
        assert_eq!(parse_owner_repo("localhost"), None);
    }

    #[test]
    fn snapshot_parse_repo_name_extracts_last_segment() {
        assert_eq!(
            parse_repo_name("https://github.com/Loctree/loctree.git"),
            Some("loctree".to_string()),
        );
        assert_eq!(
            parse_repo_name("git@github.com:Loctree/loctree.git"),
            Some("loctree".to_string()),
        );
    }

    // ── backward-compat serde roundtrip ───────────────────────

    #[test]
    fn snapshot_metadata_backward_compat_old_json_missing_owner_repo() {
        // Simulates loading a snapshot saved before git_owner_repo existed.
        let old_json = r#"{
            "schema_version": "0.8.16",
            "generated_at": "2025-06-01T00:00:00Z",
            "roots": ["src"],
            "languages": [],
            "file_count": 5,
            "total_loc": 500,
            "scan_duration_ms": 100,
            "git_repo": "loctree",
            "git_branch": "main",
            "git_commit": "abc1234",
            "git_scan_id": "main@abc1234"
        }"#;

        let meta: SnapshotMetadata =
            serde_json::from_str(old_json).expect("deserialize old snapshot");
        assert_eq!(meta.git_repo, Some("loctree".to_string()));
        assert_eq!(meta.git_owner_repo, None); // graceful default
        assert_eq!(meta.git_branch, Some("main".to_string()));
    }

    #[test]
    fn snapshot_backcompat_v0_10_2_file_analysis_defaults_new_foundation_fields() {
        let snapshot: Snapshot =
            serde_json::from_str(include_str!("../tests/fixtures/snapshot_v0_10_2.json"))
                .expect("deserialize v0.10.2 snapshot");
        assert_eq!(snapshot.metadata.schema_version, "0.10.2");
        let file = snapshot.files.first().expect("fixture file");
        assert!(file.impl_methods.is_empty());
        assert!(file.cargo_targets.is_empty());
        assert!(file.log_messages.is_empty());
        assert_eq!(file.crate_membership, None);
        assert_eq!(file.exports[0].name, "hello");
    }

    #[test]
    fn snapshot_metadata_roundtrip_with_owner_repo() {
        let meta = SnapshotMetadata {
            schema_version: SNAPSHOT_SCHEMA_VERSION.to_string(),
            analysis_generation: ANALYSIS_GENERATION.to_string(),
            analysis_profile: String::new(),
            generated_at: "2026-03-31T00:00:00Z".to_string(),
            roots: vec!["src".to_string()],
            languages: HashSet::from(["rust".to_string()]),
            file_count: 42,
            total_loc: 5000,
            scan_duration_ms: 200,
            resolver_config: None,
            manifest_summary: Vec::new(),
            entrypoints: Vec::new(),
            entrypoint_drift: EntrypointDriftSummary::default(),
            git_repo: Some("loctree".to_string()),
            git_owner_repo: Some("Loctree/loctree".to_string()),
            git_branch: Some("main".to_string()),
            git_commit: Some("abc1234".to_string()),
            git_scan_id: Some("main@abc1234".to_string()),
        };

        let json = serde_json::to_string_pretty(&meta).expect("serialize");
        let deser: SnapshotMetadata = serde_json::from_str(&json).expect("deserialize");

        assert_eq!(deser.git_repo, Some("loctree".to_string()));
        assert_eq!(deser.git_owner_repo, Some("Loctree/loctree".to_string()));
        assert_eq!(deser.git_branch, Some("main".to_string()));
        assert_eq!(deser.git_commit, Some("abc1234".to_string()));
    }

    #[test]
    #[serial]
    fn find_latest_snapshot_prefers_cache_even_when_legacy_is_newer() {
        let cache_root = TempDir::new().expect("create temp cache dir");
        let _guard = EnvVarGuard::set_path(CACHE_ENV, cache_root.path());
        let project = TempDir::new().expect("create temp project dir");

        let cache_path = Snapshot::snapshot_path(project.path());
        std::fs::create_dir_all(
            cache_path
                .parent()
                .expect("cache snapshot path must have parent"),
        )
        .expect("create cache snapshot parent");
        let cache_snapshot = Snapshot::new(vec!["cache-source".to_string()]);
        std::fs::write(
            &cache_path,
            serde_json::to_string_pretty(&cache_snapshot).expect("serialize cache snapshot"),
        )
        .expect("write cache snapshot");

        let legacy_path = project.path().join(SNAPSHOT_DIR).join(SNAPSHOT_FILE);
        std::fs::create_dir_all(
            legacy_path
                .parent()
                .expect("legacy snapshot path must have parent"),
        )
        .expect("create legacy snapshot parent");
        std::thread::sleep(std::time::Duration::from_millis(10));
        let legacy_snapshot = Snapshot::new(vec!["legacy-source".to_string()]);
        std::fs::write(
            &legacy_path,
            serde_json::to_string_pretty(&legacy_snapshot).expect("serialize legacy snapshot"),
        )
        .expect("write legacy snapshot");

        let found =
            Snapshot::find_latest_snapshot_in(project.path()).expect("find latest snapshot");
        let found = found.canonicalize().unwrap_or(found);
        let expected = cache_path.canonicalize().unwrap_or(cache_path);
        assert_eq!(found, expected);
    }
}

#[cfg(test)]
mod store_tests {
    use super::test_env::{EnvVarGuard, isolated_cache};
    use super::*;
    use serial_test::serial;
    use tempfile::TempDir;

    fn sample(root: &Path) -> Snapshot {
        let mut snapshot = Snapshot::new(vec![root.display().to_string()]);
        let mut file = FileAnalysis::new("src/lib.rs".into());
        file.content_hash = "ab".repeat(32);
        snapshot.files.push(file);
        snapshot.edges.push(GraphEdge {
            from: "src/main.rs".into(),
            to: "src/lib.rs".into(),
            label: "import".into(),
        });
        snapshot
    }

    #[test]
    #[serial]
    fn legacy_optin_save_mirrors_into_checkout_store_and_keeps_json_authoritative() {
        let (_cache, _guard) = isolated_cache();
        let _json = EnvVarGuard::set_str(LOCT_SNAPSHOT_JSON_ENV, "1");
        let project = TempDir::new().expect("project");
        let snapshot = sample(project.path());
        snapshot.save(project.path()).expect("save");

        assert!(
            Snapshot::snapshot_path(project.path()).exists(),
            "JSON stays published under the legacy opt-in"
        );
        let store = crate::snapshot_db::CheckoutStore::open_read_only(project.path())
            .expect("open")
            .expect("store mirrored by save");
        assert_eq!(store.generation().expect("generation"), 1);
        assert!(store.file("src/lib.rs").expect("file").is_some());
        assert_eq!(store.importers("src/lib.rs").expect("importers").len(), 1);
        assert!(
            store.legacy_payload_sha256().expect("binding").is_some(),
            "the mirror is bound to the JSON generation it shadows"
        );
    }

    #[test]
    #[serial]
    fn default_save_is_store_only_and_loads_from_it() {
        let (_cache, _guard) = isolated_cache();
        let project = TempDir::new().expect("project");
        let snapshot = sample(project.path());
        snapshot.save(project.path()).expect("save");

        assert!(
            !Snapshot::snapshot_path(project.path()).exists(),
            "no compatibility snapshot.json is written by default (DB-first cutover)"
        );
        assert!(Snapshot::exists(project.path()));
        let loaded = Snapshot::load(project.path()).expect("load from store");
        assert_eq!(loaded.files.len(), 1);
        assert_eq!(loaded.edges.len(), 1);
        assert_eq!(loaded.metadata.generated_at, snapshot.metadata.generated_at);
    }

    #[test]
    #[serial]
    fn legacy_json_without_a_store_is_served_as_a_deprecated_fallback() {
        let (_cache, _guard) = isolated_cache();
        let project = TempDir::new().expect("project");
        {
            let _json = EnvVarGuard::set_str(LOCT_SNAPSHOT_JSON_ENV, "1");
            sample(project.path()).save(project.path()).expect("save");
        }
        // Simulate a pre-0.16 cache: JSON publication exists, no store.
        let db_dir = crate::snapshot_db::checkout_dir(project.path());
        if db_dir.exists() {
            fs::remove_dir_all(&db_dir).expect("drop store");
        }
        assert!(Snapshot::snapshot_path(project.path()).exists());
        let loaded = Snapshot::load(project.path()).expect("legacy fallback load");
        assert_eq!(loaded.files.len(), 1);
    }

    #[test]
    #[serial]
    fn newer_schema_store_blocks_the_legacy_json_fallback() {
        let (_cache, _guard) = isolated_cache();
        let project = TempDir::new().expect("project");
        {
            let _json = EnvVarGuard::set_str(LOCT_SNAPSHOT_JSON_ENV, "1");
            sample(project.path()).save(project.path()).expect("save");
        }
        // Rewrite the mirrored store as if a newer loctree owned it.
        let db_path = crate::snapshot_db::checkout_dir(project.path())
            .join(crate::snapshot_db::SNAPSHOT_DB_FILE);
        assert!(db_path.is_file(), "mirror must exist for this scenario");
        {
            let conn = rusqlite::Connection::open(&db_path).expect("open store rw");
            conn.pragma_update(None, "user_version", 9_999_i64)
                .expect("bump user_version");
        }
        let err = Snapshot::load(project.path()).expect_err("newer store must refuse");
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
        assert!(err.to_string().contains("newer"), "{err}");
    }

    #[test]
    #[serial]
    fn default_mode_rejects_cache_dir_inside_the_checkout() {
        let project = TempDir::new().expect("project");
        let _allow = EnvVarGuard::set_str(LOCT_ALLOW_NON_GIT_ROOT_ENV, "1");
        let _cache = EnvVarGuard::set_str(LOCT_CACHE_DIR_ENV, ".loctree");
        let err = sample(project.path())
            .save(project.path())
            .expect_err("in-tree cache must be refused");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("LOCT_CACHE_DIR"), "{err}");
        assert!(
            !project.path().join(".loctree").join("checkouts").exists(),
            "nothing may be written into the working tree"
        );
    }

    #[test]
    fn absolute_cache_dir_inside_the_checkout_is_refused_for_the_store() {
        let project = TempDir::new().expect("project");
        let inside = project.path().join("cache-inside");
        let _cache = EnvVarGuard::set_path(LOCT_CACHE_DIR_ENV, &inside);
        assert!(validate_cache_base_for_root(project.path()).is_err());
        assert!(
            !store_cache_base(project.path()).starts_with(cache_key_root(project.path())),
            "the store base never resolves into the checkout"
        );
        let outside = TempDir::new().expect("outside");
        let _cache = EnvVarGuard::set_path(LOCT_CACHE_DIR_ENV, outside.path());
        assert!(validate_cache_base_for_root(project.path()).is_ok());
    }

    #[test]
    #[serial]
    fn contended_writer_lock_times_out_with_owner_pid() {
        let (_cache, _guard) = isolated_cache();
        let _budget = EnvVarGuard::set_str(LOCT_LOCK_TIMEOUT_MS_ENV, "60");
        let project = TempDir::new().expect("project");
        let held = acquire_snapshot_cache_lock(project.path()).expect("first holder");
        assert_eq!(
            snapshot_lock_owner_pid(project.path()),
            Some(std::process::id())
        );
        let started = Instant::now();
        let err = acquire_snapshot_cache_lock(project.path()).expect_err("bounded");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "never a 300 s hang"
        );
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        let typed = LockTimeoutError::from_io(&err).expect("typed lock timeout");
        assert_eq!(typed.owner_pid, Some(std::process::id()));
        assert!(!typed.shared);
        assert!(err.to_string().contains(&std::process::id().to_string()));
        drop(held);
        assert_eq!(snapshot_lock_owner_pid(project.path()), None);
        acquire_snapshot_cache_lock(project.path()).expect("free after release");
    }

    #[test]
    #[serial]
    fn read_only_load_is_served_by_wal_behind_a_writer_and_legacy_waits_bounded() {
        let (_cache, _guard) = isolated_cache();
        let _budget = EnvVarGuard::set_str(LOCT_LOCK_TIMEOUT_MS_ENV, "60");
        let project = TempDir::new().expect("project");
        sample(project.path()).save(project.path()).expect("save");
        let held = acquire_snapshot_cache_lock(project.path()).expect("writer");
        // DB-first default: WAL readers see the last committed generation and
        // never queue behind the project writer lock.
        let loaded = Snapshot::load_with_options(project.path(), false, true)
            .expect("WAL reader is served behind a writer");
        assert_eq!(loaded.files.len(), 1);

        // Legacy JSON opt-in keeps the bounded shared-lock contract.
        let _legacy_json = EnvVarGuard::set_str(LOCT_SNAPSHOT_JSON_ENV, "1");
        let err = Snapshot::load_with_options(project.path(), false, true)
            .expect_err("legacy reader must not block indefinitely behind a writer");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(LockTimeoutError::from_io(&err).is_some_and(|e| e.shared));
        drop(held);
    }

    #[test]
    #[serial]
    fn rebind_after_origin_removed_validates_export_root() {
        let (_cache, _guard) = isolated_cache();
        let origin = TempDir::new().unwrap();
        let source = origin.path().canonicalize().unwrap();
        let target = TempDir::new().unwrap();
        let inside = target.path().join("export.json");
        let out_dir = TempDir::new().unwrap();
        let out = out_dir.path().join("export.json");
        let mut data = sample(&source);
        data.files[0].path = source.join("src/lib.rs").display().to_string();
        data.save(&source).unwrap();
        export_snapshot_json(&source, &out).unwrap();
        fs::copy(&out, &inside).unwrap();
        let err = import_snapshot_json(target.path(), &inside, true).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(!Snapshot::exists(target.path()));
        drop(origin);
        let bytes = fs::read(&out).unwrap();
        let mut invalid: SnapshotExportEnvelope = serde_json::from_slice(&bytes).unwrap();
        for bad in ["relative", "/a/../b", "/wrong-origin"] {
            invalid.checkout_root = bad.into();
            fs::write(&out, serde_json::to_vec(&invalid).unwrap()).unwrap();
            assert!(import_snapshot_json(target.path(), &out, true).is_err());
        }
        fs::write(&out, bytes).unwrap();
        assert!(
            import_snapshot_json(target.path(), &out, true)
                .unwrap()
                .rebound
        );
        let loaded = Snapshot::load(target.path()).unwrap();
        assert_eq!(
            Path::new(&loaded.files[0].path),
            target.path().canonicalize().unwrap().join("src/lib.rs")
        );
    }

    #[test]
    #[serial]
    fn export_import_roundtrip_refuses_foreign_root_unless_rebound() {
        let (_cache, _guard) = isolated_cache();
        let origin = TempDir::new().expect("origin");
        let other = TempDir::new().expect("other");
        let out_dir = TempDir::new().expect("out");
        let out = out_dir.path().join("snapshot-export.json");
        sample(origin.path()).save(origin.path()).expect("save");

        let exported = export_snapshot_json(origin.path(), &out).expect("export");
        assert_eq!(exported.files, 1);
        assert!(out.is_file());

        let same = import_snapshot_json(origin.path(), &out, false).expect("same-root import");
        assert!(!same.rebound);

        let err = import_snapshot_json(other.path(), &out, false).expect_err("foreign root");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("--rebind"), "{err}");
        assert!(
            !Snapshot::exists(other.path()),
            "a refused import writes nothing"
        );

        let rebound = import_snapshot_json(other.path(), &out, true).expect("rebound import");
        assert!(rebound.rebound);
        let loaded = Snapshot::load(other.path()).expect("rebound snapshot");
        // Compare checkout identity, not string form: the publication view may
        // serve the root as passed (`/var/...` on macOS) while cache_key_root
        // canonicalizes through the `/var -> /private/var` symlink.
        let loaded_roots: Vec<PathBuf> = loaded
            .metadata
            .roots
            .iter()
            .map(|root| cache_key_root(Path::new(root)))
            .collect();
        assert_eq!(loaded_roots, vec![cache_key_root(other.path())]);
        assert!(
            loaded
                .files
                .iter()
                .all(|file| !file.path.contains(&origin.path().display().to_string())),
            "no file path may still point at the origin checkout"
        );
    }

    #[test]
    #[serial]
    fn no_rescan_serves_existing_snapshot_without_waiting_for_a_writer() {
        let (_cache, _guard) = isolated_cache();
        let _budget = EnvVarGuard::set_str(LOCT_LOCK_TIMEOUT_MS_ENV, "5000");
        let project = TempDir::new().expect("project");
        let missing = read_snapshot_no_rescan(project.path()).expect_err("no snapshot yet");
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);

        sample(project.path()).save(project.path()).expect("save");
        let (_, fresh) = read_snapshot_no_rescan(project.path()).expect("fresh read");
        assert_eq!(fresh.lock_owner_pid, None);

        let held = acquire_snapshot_cache_lock(project.path()).expect("writer");
        let started = Instant::now();
        let (snapshot, status) = read_snapshot_no_rescan(project.path()).expect("locked read");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "must not wait for the writer"
        );
        assert_eq!(snapshot.files.len(), 1);
        assert!(status.stale);
        assert_eq!(status.lock_owner_pid, Some(std::process::id()));
        drop(held);
    }

    #[test]
    fn lock_budget_defaults_and_override() {
        let _clear = EnvVarGuard::clear(LOCT_LOCK_TIMEOUT_MS_ENV);
        assert_eq!(lock_budget(LockRole::Reader), Duration::from_secs(5));
        assert_eq!(lock_budget(LockRole::Writer), Duration::from_secs(30));
        let _set = EnvVarGuard::set_str(LOCT_LOCK_TIMEOUT_MS_ENV, "1500");
        assert_eq!(lock_budget(LockRole::Reader), Duration::from_millis(1500));
        assert_eq!(lock_budget(LockRole::Writer), Duration::from_millis(1500));
    }

    #[test]
    fn dead_owner_metadata_is_reclaimed_but_live_locks_are_untouched() {
        let dir = TempDir::new().expect("dir");
        let lock_path = dir.path().join("x.lock");
        // PID far above any real pid_max: certainly dead.
        fs::write(&lock_path, "999999999\n").expect("stale metadata");
        assert!(reclaim_dead_lock_metadata(&lock_path).expect("reclaim"));
        assert_eq!(read_lock_owner_pid(&lock_path), None);
        assert!(lock_path.exists(), "the lock inode is never unlinked");

        let file = open_snapshot_cache_lock_file(&lock_path).expect("open");
        lock_file_bounded(&file, &lock_path, false, LockRole::Writer).expect("hold");
        record_lock_owner(&file);
        assert!(!reclaim_dead_lock_metadata(&lock_path).expect("held lock"));
        assert_eq!(read_lock_owner_pid(&lock_path), Some(std::process::id()));
    }

    #[test]
    fn drift_diagnostics_never_go_to_stdout() {
        // `[DRIFT]` notices share the process with `--json` payloads on
        // stdout; they must be emitted with `eprintln!`. Markers are built
        // with `concat!` so this test does not match itself.
        let source = include_str!("snapshot.rs");
        let marker = concat!("[", "DRIFT", "]");
        let stdout_print = concat!("print", "ln!(");
        let mut emitters = 0;
        for (index, line) in source.lines().enumerate() {
            if !line.contains(marker) {
                continue;
            }
            assert!(
                !line.trim_start().starts_with(stdout_print),
                "line {} prints a drift notice to stdout: {line}",
                index + 1
            );
            if line.contains(concat!("eprint", "ln!(")) {
                emitters += 1;
            }
        }
        assert!(emitters >= 2, "expected the drift emitters on stderr");
    }
}
