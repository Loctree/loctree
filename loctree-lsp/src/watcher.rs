//! Background filesystem watcher with debounced rescan + scan-progress
//! notifications.
//!
//! Design:
//! - A single `notify::RecommendedWatcher` subscribes to the workspace
//!   root at start-up.
//! - Filesystem events flow through a `tokio::sync::mpsc` channel into a
//!   background tokio task.
//! - The task collects events for `debounce_ms` after the first event of
//!   a batch fires, then triggers a full rescan via the analyzer's
//!   `run_init_with_options`.
//! - During the rescan the server emits `loctree/scanProgress`
//!   notifications (`scanning` → `done` or `scanning` → `failed`).
//! - Snapshot replacement is atomic: the rescan commits a new generation of
//!   the per-checkout snapshot store in the global cache, and the LSP backend's
//!   `SnapshotState::load` swaps the in-RAM `Arc<RwLock<...>>` value.
//!
//! 𝚅𝚒𝚋𝚎𝚌𝚛𝚊𝚏𝚝𝚎𝚍. with AI Agents by Vetcoders ⓒ 2025-2026 Vetcoders

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tower_lsp::lsp_types::notification::Notification;

/// Default debounce window when init options don't provide one.
pub const DEFAULT_DEBOUNCE_MS: u64 = 300;

/// Fallback when init options don't say otherwise — watcher is on by default.
pub const DEFAULT_ENABLED: bool = true;

/// Default polling tick when collecting events from the watcher channel.
pub const POLL_INTERVAL_MS: u64 = 50;

/// One resident root's pending watcher action.
///
/// `reload_only` re-reads `CheckoutStore` and does not acquire a scan.
/// A later fresh mark clears it: a HEAD change must win over a store touch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RescanRequest {
    pub fresh: bool,
    pub reload_only: bool,
}

/// Coalesce arbitrarily many notifications into one bit per resident root.
/// The wake channel carries no paths; edits remain pending during scans and
/// backoff even when its single slot is already occupied.
#[derive(Clone, Default)]
pub struct PendingRescans(Arc<Mutex<BTreeMap<PathBuf, RescanRequest>>>);

impl PendingRescans {
    pub fn mark(&self, root: &Path, fresh: bool) {
        self.merge(
            root,
            RescanRequest {
                fresh,
                reload_only: false,
            },
        );
    }

    pub fn mark_reload_only(&self, root: &Path) {
        self.merge(
            root,
            RescanRequest {
                fresh: false,
                reload_only: true,
            },
        );
    }

    pub(crate) fn merge(&self, root: &Path, request: RescanRequest) {
        let mut pending = self.0.lock().unwrap_or_else(|error| error.into_inner());
        pending
            .entry(root.to_path_buf())
            .and_modify(|value| {
                value.fresh |= request.fresh;
                value.reload_only = value.reload_only && request.reload_only;
            })
            .or_insert(request);
    }

    pub(crate) fn has_source_change(&self, root: &Path) -> bool {
        self.0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(root)
            .is_some_and(|request| !request.reload_only)
    }

    pub fn take(&self) -> BTreeMap<PathBuf, RescanRequest> {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(|error| error.into_inner()))
    }
}

/// The same extension/ignore authority used by a source scan, with explicit
/// control inputs and cache output boundaries. Rebuilt after each scan so
/// changes to ignore files and the Git index take effect.
pub struct WatcherInputs {
    root: PathBuf,
    cache_root: PathBuf,
    options: loctree::types::Options,
    extensions: Option<HashSet<String>>,
    gitignore: Option<loctree::fs_utils::GitIgnoreChecker>,
    pub git_dirs: Vec<PathBuf>,
}

impl WatcherInputs {
    pub fn new(root: &Path) -> Self {
        let parsed = loctree::snapshot::unified_scan_args(root, false);
        let ignores = loctree::fs_utils::build_ignore_matchers(&parsed.ignore_patterns, root);
        let cache = loctree::snapshot::cache_base_dir();
        Self {
            root: root.to_path_buf(),
            cache_root: if cache.is_absolute() {
                cache
            } else {
                root.join(cache)
            },
            options: loctree::types::Options {
                ignore_paths: ignores.ignore_paths,
                ignore_globs: ignores.ignore_globs,
                use_gitignore: true,
                ..Default::default()
            },
            extensions: parsed.extensions,
            gitignore: loctree::fs_utils::GitIgnoreChecker::new(root),
            git_dirs: git_control_dirs(root),
        }
    }

    pub fn configuration_input(&self, path: &Path) -> bool {
        if self.git_dirs.iter().any(|dir| {
            path.strip_prefix(dir).ok().is_some_and(|relative| {
                matches!(
                    relative.to_str(),
                    Some(
                        "HEAD" | "index" | "config" | "commondir" | "packed-refs" | "info/exclude"
                    )
                ) || relative.starts_with("refs")
            })
        }) {
            return true;
        }
        let Ok(relative) = path.strip_prefix(&self.root) else {
            return false;
        };
        relative == Path::new(".git")
            || relative == Path::new(".loctree/config.toml")
            || matches!(
                path.file_name().and_then(|name| name.to_str()),
                Some(
                    ".gitignore" | ".gitattributes" | ".loctignore" | ".loctreeignore" | "py.typed"
                )
            )
            || matches!(
                path.extension().and_then(|ext| ext.to_str()),
                Some("json" | "jsonc" | "json5" | "toml" | "cfg" | "ini" | "yaml" | "yml")
            )
    }

    pub(crate) fn event_request(
        &self,
        event: &notify::Event,
        config: &WatcherConfig,
    ) -> Option<RescanRequest> {
        let calm = calm_active(config);
        let structural = matches!(
            event.kind,
            notify::EventKind::Create(_)
                | notify::EventKind::Remove(_)
                | notify::EventKind::Modify(notify::event::ModifyKind::Name(_))
        );
        let mut fresh = !calm && (event.need_rescan() || event.paths.is_empty());
        let mut relevant = fresh;
        for path in &event.paths {
            if self.relevant(path, structural, config) {
                relevant = true;
                // In calm mode only Git controls require a scan. Even a
                // create/rename of the DB or WAL is a publication hint.
                fresh |= self.configuration_input(path) || (!calm && structural);
            }
        }
        relevant.then_some(RescanRequest {
            fresh,
            reload_only: calm && !fresh,
        })
    }

    pub fn relevant(&self, path: &Path, structural: bool, config: &WatcherConfig) -> bool {
        if calm_active(config) {
            return calm_relevant(self, path, structural, config);
        }
        if !should_trigger_rescan(path, config) {
            return false;
        }
        if path == self.root.join(".loctree/config.toml") {
            return true;
        }
        // Cache writes are outputs, even when LOCT_CACHE_DIR is inside a
        // workspace and even when an artifact has a source-like extension.
        if self.cache_root != self.root && path.starts_with(&self.cache_root) {
            return false;
        }
        if self.git_dirs.iter().any(|dir| path.starts_with(dir)) {
            return self.configuration_input(path);
        }
        let Ok(relative) = path.strip_prefix(&self.root) else {
            return false;
        };
        if relative == Path::new(".loctree/config.toml") || relative == Path::new(".git") {
            return true;
        }
        if relative.as_os_str().is_empty() {
            return false;
        }
        if relative.components().any(|part| {
            let std::path::Component::Normal(name) = part else {
                return false;
            };
            let name = name.to_string_lossy();
            name.starts_with('.') && !loctree::fs_utils::is_allowed_hidden(&name)
        }) {
            return false;
        }
        if relative.file_name().is_some_and(|name| name == "py.typed") {
            return true;
        }
        if loctree::fs_utils::should_ignore(path, &self.options, self.gitignore.as_ref()) {
            return false;
        }
        if path.is_dir() {
            return structural;
        }
        loctree::fs_utils::matches_extension(path, self.extensions.as_ref())
            || loctree::fs_utils::matches_extensionless_source_shebang(path, self.extensions.as_ref())
            || loctree::fs_utils::matches_extensionless_text(path)
            // Deleted/renamed extensionless entrypoints cannot be inspected
            // for a shebang after the event, so preserve that invalidation.
            || (structural && !path.exists() && path.extension().is_none())
    }
}

fn git_control_dirs(root: &Path) -> Vec<PathBuf> {
    let Some(dotgit) = root
        .ancestors()
        .map(|dir| dir.join(".git"))
        .find(|path| path.exists())
    else {
        return Vec::new();
    };
    let git_dir = if dotgit.is_dir() {
        dotgit
    } else {
        let Ok(contents) = std::fs::read_to_string(&dotgit) else {
            return Vec::new();
        };
        let Some(value) = contents.trim().strip_prefix("gitdir: ") else {
            return Vec::new();
        };
        let value = PathBuf::from(value);
        if value.is_absolute() {
            value
        } else {
            dotgit.parent().unwrap_or(root).join(value)
        }
    };
    let git_dir = git_dir.canonicalize().unwrap_or(git_dir);
    let mut dirs = vec![git_dir.clone()];
    if let Ok(common) = std::fs::read_to_string(git_dir.join("commondir")) {
        let value = PathBuf::from(common.trim());
        let common = if value.is_absolute() {
            value
        } else {
            git_dir.join(value)
        };
        let common = common.canonicalize().unwrap_or(common);
        if common != git_dir {
            dirs.push(common);
        }
    }
    dirs
}

/// Phase of a scan progress notification.
///
/// JSON-serialized as lowercase string for simple client consumption.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScanPhase {
    Scanning,
    Composing,
    Done,
    Failed,
}

impl ScanPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            ScanPhase::Scanning => "scanning",
            ScanPhase::Composing => "composing",
            ScanPhase::Done => "done",
            ScanPhase::Failed => "failed",
        }
    }
}

/// Payload of `loctree/scanProgress` notifications.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScanProgress {
    pub phase: String,
    pub files_processed: usize,
    pub total_files: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eta_seconds: Option<f64>,
    /// Optional message — populated on `failed` to carry the cause.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Stable class of a failed rescan: `enospc` or `other`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Class of a failed workspace rescan, named on `loctree/scanProgress`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RescanFailureReason {
    /// POSIX ENOSPC / `ErrorKind::StorageFull` / "no space left on device".
    Enospc,
    /// Any other rescan or snapshot-reload error.
    Other,
}

impl RescanFailureReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Enospc => "enospc",
            Self::Other => "other",
        }
    }

    pub fn from_message(message: &str) -> Self {
        if looks_like_enospc(message) {
            Self::Enospc
        } else {
            Self::Other
        }
    }

    pub fn from_io(err: &std::io::Error) -> Self {
        if err.kind() == std::io::ErrorKind::StorageFull {
            return Self::Enospc;
        }
        #[cfg(unix)]
        {
            if err.raw_os_error() == Some(libc::ENOSPC) {
                return Self::Enospc;
            }
        }
        Self::from_message(&err.to_string())
    }

    pub fn from_error(err: &(dyn std::error::Error + 'static)) -> Self {
        let mut current: Option<&(dyn std::error::Error + 'static)> = Some(err);
        while let Some(cause) = current {
            if let Some(io_err) = cause.downcast_ref::<std::io::Error>()
                && Self::from_io(io_err) == Self::Enospc
            {
                return Self::Enospc;
            }
            if Self::from_message(&cause.to_string()) == Self::Enospc {
                return Self::Enospc;
            }
            current = cause.source();
        }
        Self::Other
    }
}

fn looks_like_enospc(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("enospc")
        || lower.contains("no space left")
        || lower.contains("not enough space")
        || lower.contains("disk full")
}

/// Exponential backoff for repeated event-driven rescan failures.
///
/// The watcher keeps collecting filesystem events; this type only
/// decides whether `run_scan` is eligible. A successful rescan resets it.
#[derive(Debug, Clone, Default)]
pub struct RescanBackoff {
    consecutive_failures: u32,
    next_eligible: Option<Instant>,
    last_reason: Option<RescanFailureReason>,
}

impl RescanBackoff {
    pub const BASE_DELAY: Duration = Duration::from_millis(250);
    pub const MAX_DELAY: Duration = Duration::from_secs(30);

    pub fn delay_for_attempt(attempt: u32) -> Duration {
        if attempt == 0 {
            return Duration::ZERO;
        }
        let exp = (attempt - 1).min(7);
        Self::BASE_DELAY
            .saturating_mul(1u32 << exp)
            .min(Self::MAX_DELAY)
    }

    pub fn consecutive_failures(&self) -> u32 {
        self.consecutive_failures
    }

    pub fn last_reason(&self) -> Option<RescanFailureReason> {
        self.last_reason
    }

    pub fn remaining(&self, now: Instant) -> Option<Duration> {
        let deadline = self.next_eligible?;
        let wait = deadline.checked_duration_since(now)?;
        if wait.is_zero() { None } else { Some(wait) }
    }

    pub fn allow(&self, now: Instant) -> bool {
        match self.next_eligible {
            None => true,
            Some(deadline) => now >= deadline,
        }
    }

    pub fn record_failure(&mut self, now: Instant, reason: RescanFailureReason) -> Duration {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        self.last_reason = Some(reason);
        let delay = Self::delay_for_attempt(self.consecutive_failures);
        self.next_eligible = Some(now + delay);
        delay
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn deferred_progress(&self, now: Instant) -> Option<ScanProgress> {
        let remaining = self.remaining(now)?;
        let reason = self.last_reason.unwrap_or(RescanFailureReason::Other);
        Some(ScanProgress::failed_with_reason(
            format!(
                "rescan deferred: {} (retry in {}ms)",
                reason.as_str(),
                remaining.as_millis()
            ),
            reason,
        ))
    }

    pub fn failure_progress(&self, detail: impl Into<String>) -> ScanProgress {
        let reason = self.last_reason.unwrap_or(RescanFailureReason::Other);
        ScanProgress::failed_with_reason(format!("{}: {}", reason.as_str(), detail.into()), reason)
    }
}

/// Count summary for a completed scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanStats {
    pub files_processed: usize,
    pub total_files: usize,
}

impl ScanProgress {
    pub fn phase_only(phase: ScanPhase) -> Self {
        Self {
            phase: phase.as_str().into(),
            files_processed: 0,
            total_files: 0,
            eta_seconds: None,
            message: None,
            reason: None,
        }
    }

    pub fn with_counts(phase: ScanPhase, stats: ScanStats) -> Self {
        Self {
            phase: phase.as_str().into(),
            files_processed: stats.files_processed,
            total_files: stats.total_files,
            eta_seconds: None,
            message: None,
            reason: None,
        }
    }

    pub fn failed(message: impl Into<String>) -> Self {
        let message = message.into();
        let kind = RescanFailureReason::from_message(&message);
        Self::failed_with_reason(message, kind)
    }

    pub fn failed_with_reason(message: impl Into<String>, reason: RescanFailureReason) -> Self {
        Self {
            phase: ScanPhase::Failed.as_str().into(),
            files_processed: 0,
            total_files: 0,
            eta_seconds: None,
            message: Some(message.into()),
            reason: Some(reason.as_str().into()),
        }
    }
}

/// `loctree/scanProgress` notification handle.
pub enum LoctreeScanProgress {}

impl Notification for LoctreeScanProgress {
    const METHOD: &'static str = "loctree/scanProgress";
    type Params = ScanProgress;
}

/// Configuration extracted from LSP `initialize` options.
#[derive(Debug, Clone)]
pub struct WatcherConfig {
    pub enabled: bool,
    pub debounce: Duration,
    pub include_patterns: Vec<String>,
    pub exclude_patterns: Vec<String>,
    /// Default. Watches HEAD, its branch ref and the checkout store.
    pub calm: bool,
}

impl Default for WatcherConfig {
    fn default() -> Self {
        Self {
            enabled: DEFAULT_ENABLED,
            debounce: Duration::from_millis(DEFAULT_DEBOUNCE_MS),
            include_patterns: Vec::new(),
            exclude_patterns: Vec::new(),
            calm: true,
        }
    }
}

/// Calm mode is the default. A non-empty include list opts back into the
/// source-tree filter so an explicit watcher config keeps its old meaning.
pub fn calm_active(config: &WatcherConfig) -> bool {
    config.calm && config.include_patterns.is_empty()
}

/// HEAD belongs to the worktree, while branch refs belong to the common dir.
/// Read it on candidate ref events too, so a switch immediately retires the
/// old ref even if the debounced scan has not started yet.
fn active_branch_ref(dirs: &[PathBuf]) -> Option<PathBuf> {
    let head = std::fs::read_to_string(dirs.first()?.join("HEAD")).ok()?;
    let branch = head.trim().strip_prefix("ref: refs/heads/")?;
    if branch.contains(['\\', ':'])
        || branch
            .split('/')
            .any(|part| matches!(part, "" | "." | ".."))
    {
        return None;
    }
    Some(dirs.last()?.join("refs/heads").join(branch))
}

/// Watch parents so atomic Git lockfile renames don't detach file watches.
/// For unborn or packed branches, follow directory creation down to the ref.
pub fn control_watch_paths(root: &Path) -> Vec<PathBuf> {
    let mut targets = Vec::new();
    let dirs = git_control_dirs(root);
    if let Some(git) = dirs.first() {
        targets.push(git.clone());
        if let Some(branch) = active_branch_ref(&dirs)
            && let Some(parent) = branch.ancestors().skip(1).find(|p| p.is_dir())
            && parent != git
        {
            targets.push(parent.to_owned());
        }
    }
    let checkout = loctree::snapshot_db::checkout_dir(root);
    let _ = std::fs::create_dir_all(&checkout);
    targets.push(checkout);
    targets
}

/// Attach either calm control paths or the legacy recursive root watch.
pub fn attach_watches<W: notify::Watcher>(
    watcher: &mut W,
    root: &Path,
    calm: bool,
) -> Vec<PathBuf> {
    let mut attached = Vec::new();
    let mut watch = |path: &Path, mode: notify::RecursiveMode| match watcher.watch(path, mode) {
        Ok(()) => attached.push(path.to_path_buf()),
        Err(err) => tracing::warn!("loctree watcher.watch failed for {}: {err}", path.display()),
    };
    if calm {
        for target in control_watch_paths(root) {
            watch(&target, notify::RecursiveMode::NonRecursive);
        }
    } else {
        watch(root, notify::RecursiveMode::Recursive);
        for git in git_control_dirs(root) {
            if !git.starts_with(root) {
                watch(&git, notify::RecursiveMode::Recursive);
            }
        }
    }
    attached
}

/// Reconcile the union: two resident roots can share a ref directory.
pub(crate) fn retarget_controls<W: notify::Watcher>(
    watcher: &mut W,
    roots: &BTreeSet<PathBuf>,
    watched: &mut BTreeSet<PathBuf>,
) {
    let desired: BTreeSet<_> = roots
        .iter()
        .flat_map(|root| control_watch_paths(root))
        .collect();
    for path in &desired {
        if !watched.contains(path) {
            match watcher.watch(path, notify::RecursiveMode::NonRecursive) {
                Ok(()) => {
                    watched.insert(path.clone());
                }
                Err(err) => tracing::warn!("loctree watcher.watch failed for {path:?}: {err}"),
            }
        }
    }
    watched.retain(|path| {
        if desired.contains(path) {
            return true;
        }
        if let Err(err) = watcher.unwatch(path) {
            tracing::warn!("loctree watcher.unwatch failed for {path:?}: {err}");
        }
        false
    });
}

fn calm_relevant(
    inputs: &WatcherInputs,
    path: &Path,
    structural: bool,
    config: &WatcherConfig,
) -> bool {
    if config
        .exclude_patterns
        .iter()
        .any(|pat| path.to_string_lossy().contains(pat.as_str()))
    {
        return false;
    }
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    if let Some(git) = inputs.git_dirs.first() {
        if path == git.join("HEAD") {
            return true;
        }
        if inputs
            .git_dirs
            .last()
            .is_some_and(|common| path.starts_with(common.join("refs")))
            && let Some(branch) = active_branch_ref(&inputs.git_dirs)
        {
            return path == branch || (structural && branch.starts_with(path));
        }
    }
    store_file(name)
        && path
            .parent()
            .is_some_and(|dir| dir == loctree::snapshot_db::checkout_dir(&inputs.root))
}

fn store_file(name: &str) -> bool {
    loctree::snapshot_db::snapshot_db_generation(name.strip_suffix("-wal").unwrap_or(name))
        .is_some()
}

fn calm_named_control(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    // This public prefilter has no root. WatcherInputs checks the exact
    // worktree and active branch before the backend accepts a notification.
    if let Some(refs) = path.ancestors().find(|p| p.ends_with("refs/heads")) {
        return refs != path && !refs.ends_with("logs/refs/heads");
    }
    if path
        .components()
        .any(|part| matches!(part.as_os_str().to_str(), Some("logs" | "objects" | "refs")))
    {
        return false;
    }
    name == "HEAD" || store_file(name)
}

/// Parse the `initializationOptions` blob the client passed at startup.
///
/// Honored keys (all optional, all under the `loctree.watcher.*` namespace):
/// - `loctree.watcher.enabled`         — bool, default true
/// - `loctree.watcher.debounceMs`      — u64,  default 300
/// - `loctree.watcher.includePatterns` — array of glob strings
/// - `loctree.watcher.excludePatterns` — array of glob strings
/// - `loctree.watcher.calm`            — bool, default true
///
/// Accepts both nested (`{"loctree":{"watcher":{...}}}`) and flat
/// (`{"loctree.watcher.enabled":true}`) shapes.
pub fn config_from_options(options: Option<&Value>) -> WatcherConfig {
    let mut cfg = WatcherConfig::default();
    let Some(options) = options else { return cfg };

    if let Some(enabled) = lookup_bool(options, &["loctree", "watcher", "enabled"]) {
        cfg.enabled = enabled;
    }
    if let Some(ms) = lookup_u64(options, &["loctree", "watcher", "debounceMs"]) {
        cfg.debounce = Duration::from_millis(ms);
    }
    if let Some(patterns) = lookup_string_array(options, &["loctree", "watcher", "includePatterns"])
    {
        cfg.include_patterns = patterns;
    }
    if let Some(patterns) = lookup_string_array(options, &["loctree", "watcher", "excludePatterns"])
    {
        cfg.exclude_patterns = patterns;
    }
    if let Some(calm) = lookup_bool(options, &["loctree", "watcher", "calm"]) {
        cfg.calm = calm;
    }
    cfg
}

/// Decide whether a filesystem path should trigger a rescan.
///
/// Excludes always win over includes; an empty include list means
/// "include everything". Pattern matching is suffix-based for now —
/// a true glob layer can come later if any of the rejected paths show
/// up in agent traces.
pub fn should_trigger_rescan(path: &Path, cfg: &WatcherConfig) -> bool {
    let path_str = path.to_string_lossy();
    if cfg
        .exclude_patterns
        .iter()
        .any(|pat| path_str.contains(pat.as_str()))
    {
        return false;
    }
    if cfg.include_patterns.is_empty() {
        return if cfg.calm {
            calm_named_control(path)
        } else {
            true
        };
    }
    cfg.include_patterns
        .iter()
        .any(|pat| path_str.contains(pat.as_str()))
}

fn lookup_bool(value: &Value, path: &[&str]) -> Option<bool> {
    lookup_nested(value, path)
        .or_else(|| lookup_flat(value, path))
        .and_then(|v| v.as_bool())
}

fn lookup_u64(value: &Value, path: &[&str]) -> Option<u64> {
    lookup_nested(value, path)
        .or_else(|| lookup_flat(value, path))
        .and_then(|v| v.as_u64())
}

fn lookup_string_array(value: &Value, path: &[&str]) -> Option<Vec<String>> {
    lookup_nested(value, path)
        .or_else(|| lookup_flat(value, path))
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        })
}

fn lookup_nested<'a>(value: &'a Value, path: &[&str]) -> Option<&'a Value> {
    let mut cursor = value;
    for key in path {
        cursor = cursor.get(key)?;
    }
    Some(cursor)
}

fn lookup_flat<'a>(value: &'a Value, path: &[&str]) -> Option<&'a Value> {
    let flat_key = path.join(".");
    value.get(&flat_key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;

    fn git_fixture() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("workspace");
        let root = dir.path().canonicalize().expect("canonical workspace");
        assert!(
            std::process::Command::new("git")
                .args(["init", "--quiet"])
                .arg(&root)
                .status()
                .expect("git init")
                .success()
        );
        (dir, root)
    }

    #[test]
    fn ignored_logs_and_cache_outputs_do_not_trigger_scan_feedback() {
        let (_dir, root) = git_fixture();
        std::fs::write(root.join(".gitignore"), "logs/\n").expect("gitignore");
        std::fs::write(root.join(".loctignore"), "scratch/\n").expect("loctignore");
        std::fs::create_dir_all(root.join("logs")).expect("logs directory");
        std::fs::create_dir_all(root.join("scratch")).expect("scratch directory");
        std::fs::write(root.join("logs/trace.json"), "{}").expect("ignored log");
        std::fs::write(root.join("scratch/temp.rs"), "fn temporary() {}").expect("ignored source");
        let mut inputs = WatcherInputs::new(&root);
        inputs.cache_root = root.join("local-cache");
        let config = WatcherConfig::default();
        for path in [
            "logs/trace.json",
            "scratch/temp.rs",
            ".hidden/log.txt",
            ".loctree/snapshot.json",
            "local-cache/objects/123/snapshot.json",
        ] {
            assert!(
                !inputs.relevant(&root.join(path), true, &config),
                "output/noise triggered scan: {path}"
            );
        }
        assert!(!inputs.relevant(&root.join("src/new.rs"), true, &config));
        assert!(!inputs.relevant(&root.join("src/deleted.rs"), true, &config));
        assert!(!inputs.relevant(&root.join("scripts/removed-tool"), true, &config));
        let legacy = WatcherConfig {
            calm: false,
            ..WatcherConfig::default()
        };
        assert!(inputs.relevant(&root.join("src/new.rs"), true, &legacy));
        assert!(inputs.relevant(&root.join("src/deleted.rs"), true, &legacy));
        assert!(inputs.relevant(&root.join("scripts/removed-tool"), true, &legacy));
    }

    #[test]
    fn analysis_configuration_and_git_refs_remain_scan_inputs() {
        let (_dir, root) = git_fixture();
        let inputs = WatcherInputs::new(&root);
        let config = WatcherConfig::default();
        for path in [
            ".loctree/config.toml",
            ".gitignore",
            ".loctignore",
            "Cargo.toml",
            "tsconfig.json",
            ".git/HEAD",
            ".git/refs/heads/topic",
            ".git/packed-refs",
        ] {
            assert!(
                inputs.configuration_input(&root.join(path)),
                "not marked fresh: {path}"
            );
        }
        assert!(
            inputs.relevant(&root.join(".git/HEAD"), false, &config),
            "HEAD is the calm watch"
        );
        for path in [
            ".loctree/config.toml",
            ".gitignore",
            "Cargo.toml",
            ".git/refs/heads/topic",
            ".git/packed-refs",
        ] {
            assert!(
                !inputs.relevant(&root.join(path), false, &config),
                "calm mode rescanned {path}"
            );
        }
        assert!(!inputs.relevant(&root.join(".git/logs/HEAD"), true, &config));
        assert!(!inputs.relevant(&root.join(".git/objects/ab/123"), true, &config));
        assert!(!inputs.relevant(&root, false, &config));
    }

    #[test]
    fn worktree_control_files_are_found_outside_the_checkout() {
        let checkout = tempfile::tempdir().expect("checkout");
        let external = tempfile::tempdir().expect("external git directory");
        let root = checkout.path().canonicalize().expect("root");
        let common = external.path().canonicalize().expect("common");
        let git_dir = common.join("worktrees/topic");
        std::fs::create_dir_all(&git_dir).expect("worktree gitdir");
        std::fs::write(git_dir.join("commondir"), "../..\n").expect("commondir");
        std::fs::write(
            root.join(".git"),
            format!("gitdir: {}\n", git_dir.display()),
        )
        .expect("gitdir pointer");
        std::fs::create_dir_all(common.join("refs/heads/team")).unwrap();
        std::fs::write(git_dir.join("HEAD"), "ref: refs/heads/team/topic\n").unwrap();
        let inputs = WatcherInputs::new(&root);
        assert_eq!(inputs.git_dirs, vec![git_dir.clone(), common.clone()]);
        assert!(inputs.relevant(&git_dir.join("HEAD"), false, &WatcherConfig::default()));
        assert!(inputs.relevant(
            &common.join("refs/heads/team/topic"),
            true,
            &WatcherConfig::default()
        ));
        assert!(!inputs.relevant(&common.join("HEAD"), true, &WatcherConfig::default()));
        assert!(control_watch_paths(&root).contains(&common.join("refs/heads/team")));
        assert!(!inputs.relevant(
            &common.join("refs/heads/topic"),
            false,
            &WatcherConfig::default()
        ));
        assert!(!inputs.relevant(
            &common.join("logs/refs/heads/topic"),
            true,
            &WatcherConfig::default()
        ));
    }

    #[test]
    fn calm_retargets_active_ref_and_handles_detached_head() {
        let (_dir, root) = git_fixture();
        let git = root.join(".git");
        let head = git.join("HEAD");
        let cfg = WatcherConfig::default();
        std::fs::write(&head, "ref: refs/heads/first\n").unwrap();
        let first = git.join("refs/heads/first");
        let next = git.join("refs/heads/team/next");
        let inputs = WatcherInputs::new(&root);
        assert!(inputs.relevant(&first, true, &cfg));
        assert!(should_trigger_rescan(&first, &cfg));
        assert!(!inputs.relevant(&next, true, &cfg));
        let mut watcher = notify::NullWatcher;
        let mut watched = attach_watches(&mut watcher, &root, true)
            .into_iter()
            .collect::<BTreeSet<_>>();
        let roots = BTreeSet::from([root.clone()]);
        assert!(watched.contains(&git));
        assert!(watched.contains(first.parent().unwrap()));
        std::fs::write(&head, "ref: refs/heads/team/next\r\n").unwrap();
        assert!(!inputs.relevant(&first, true, &cfg));
        assert!(inputs.relevant(&next, true, &cfg));
        assert!(inputs.relevant(&git.join("refs/heads/team"), true, &cfg));
        std::fs::create_dir_all(next.parent().unwrap()).unwrap();
        retarget_controls(&mut watcher, &roots, &mut watched);
        assert!(!watched.contains(first.parent().unwrap()));
        assert!(watched.contains(next.parent().unwrap()));
        std::fs::write(&head, "a".repeat(40)).unwrap();
        assert!(!inputs.relevant(&next, true, &cfg));
        assert!(inputs.relevant(&head, true, &cfg));
        retarget_controls(&mut watcher, &roots, &mut watched);
        assert!(!watched.contains(next.parent().unwrap()));
    }

    #[test]
    fn saturated_wake_keeps_all_pending_roots_and_structural_edits() {
        let pending = PendingRescans::default();
        let producer = pending.clone();
        let (wake, mut receiver) = tokio::sync::mpsc::channel::<()>(1);
        for i in 0..10_000 {
            producer.mark(Path::new("/workspace/first"), i == 50);
            producer.mark(Path::new("/workspace/second"), false);
            let _ = wake.try_send(());
        }
        assert!(receiver.try_recv().is_ok());
        assert!(receiver.try_recv().is_err());
        let batch = pending.take();
        assert_eq!(batch.len(), 2);
        assert!(batch[Path::new("/workspace/first")].fresh);
        assert!(!batch[Path::new("/workspace/second")].fresh);
        // An edit arriving while the consumer is scanning remains for the
        // next batch, even though the previous batch has already been taken.
        producer.mark(Path::new("/workspace/second"), true);
        assert!(pending.take()[Path::new("/workspace/second")].fresh);
        assert!(pending.take().is_empty());
    }

    #[test]
    fn config_defaults_when_no_options() {
        let cfg = config_from_options(None);
        assert!(cfg.enabled);
        assert!(cfg.calm);
        assert_eq!(cfg.debounce, Duration::from_millis(DEFAULT_DEBOUNCE_MS));
        assert!(cfg.include_patterns.is_empty());
        assert!(cfg.exclude_patterns.is_empty());
    }

    #[test]
    fn config_reads_nested_options() {
        let opts = json!({
            "loctree": {
                "watcher": {
                    "enabled": false,
                    "debounceMs": 500,
                    "includePatterns": ["src/", "tests/"],
                    "excludePatterns": ["target/", ".git/"]
                }
            }
        });
        let cfg = config_from_options(Some(&opts));
        assert!(!cfg.enabled);
        assert_eq!(cfg.debounce, Duration::from_millis(500));
        assert_eq!(cfg.include_patterns, vec!["src/", "tests/"]);
        assert_eq!(cfg.exclude_patterns, vec!["target/", ".git/"]);
    }

    #[test]
    fn config_reads_flat_keys() {
        let opts = json!({
            "loctree.watcher.enabled": false,
            "loctree.watcher.debounceMs": 250
        });
        let cfg = config_from_options(Some(&opts));
        assert!(!cfg.enabled);
        assert_eq!(cfg.debounce, Duration::from_millis(250));
    }

    #[test]
    fn config_falls_back_to_defaults_on_missing_keys() {
        let opts = json!({ "loctree": { "other": { "thing": 1 } } });
        let cfg = config_from_options(Some(&opts));
        assert!(cfg.enabled);
        assert_eq!(cfg.debounce, Duration::from_millis(DEFAULT_DEBOUNCE_MS));
    }

    #[test]
    fn should_trigger_rescan_includes_all_when_no_filters() {
        let cfg = WatcherConfig {
            calm: false,
            ..WatcherConfig::default()
        };
        assert!(should_trigger_rescan(&PathBuf::from("src/lib.rs"), &cfg));
        assert!(should_trigger_rescan(
            &PathBuf::from("docs/SHIPPING.md"),
            &cfg
        ));
    }

    #[test]
    fn calm_accepts_only_own_database_and_wal() {
        let (_dir, root) = git_fixture();
        let inputs = WatcherInputs::new(&root);
        let cfg = WatcherConfig::default();
        let dir = loctree::snapshot_db::checkout_dir(&root);
        for name in ["snapshot-v15.db", "snapshot-v20.db", "snapshot-v123.db-wal"] {
            assert!(inputs.relevant(&dir.join(name), false, &cfg));
            assert!(!inputs.relevant(&dir.join("nested").join(name), false, &cfg));
            assert!(!inputs.relevant(&root.join(name), true, &cfg));
        }
        assert!(!inputs.relevant(&dir.join("snapshot-v15.db-shm"), true, &cfg));
    }

    #[test]
    fn calm_store_events_only_reload_unless_git_also_changed() {
        use notify::{Event, EventKind, event::*};
        let (_dir, root) = git_fixture();
        let inputs = WatcherInputs::new(&root);
        let cfg = WatcherConfig::default();
        let dir = loctree::snapshot_db::checkout_dir(&root);
        let reload = RescanRequest {
            fresh: false,
            reload_only: true,
        };
        let scan = RescanRequest {
            fresh: true,
            reload_only: false,
        };
        for kind in [
            EventKind::Create(CreateKind::File),
            EventKind::Modify(ModifyKind::Name(RenameMode::Both)),
            EventKind::Modify(ModifyKind::Data(DataChange::Content)),
            EventKind::Remove(RemoveKind::File),
        ] {
            for name in ["snapshot-v15.db", "snapshot-v20.db", "snapshot-v123.db-wal"] {
                let event = Event::new(kind)
                    .add_path(dir.join("ignored.tmp"))
                    .add_path(dir.join(name));
                assert_eq!(inputs.event_request(&event, &cfg), Some(reload));
                let mixed = event.add_path(root.join(".git/HEAD"));
                assert_eq!(inputs.event_request(&mixed, &cfg), Some(scan));
            }
        }
        let pending = PendingRescans::default();
        pending.merge(&root, reload);
        pending.merge(&root, scan);
        pending.merge(&root, reload);
        assert_eq!(pending.take()[&root], scan);
    }

    #[test]
    fn calm_default_includes_wal_publications() {
        let cfg = WatcherConfig::default();
        assert!(!should_trigger_rescan(&PathBuf::from("src/lib.rs"), &cfg));
        assert!(!should_trigger_rescan(
            &PathBuf::from("docs/SHIPPING.md"),
            &cfg
        ));
        assert!(should_trigger_rescan(&PathBuf::from(".git/HEAD"), &cfg));
        assert!(should_trigger_rescan(
            &PathBuf::from("checkouts/snapshot-v15.db"),
            &cfg
        ));
        assert!(should_trigger_rescan(
            &PathBuf::from("checkouts/snapshot-v15.db-wal"),
            &cfg
        ));
        assert!(!should_trigger_rescan(
            &PathBuf::from(".git/objects/aa/bb"),
            &cfg
        ));
        assert!(!should_trigger_rescan(
            &PathBuf::from(".git/logs/HEAD"),
            &cfg
        ));
    }

    #[test]
    fn should_trigger_rescan_respects_exclude() {
        let cfg = WatcherConfig {
            calm: false,
            exclude_patterns: vec!["target/".into(), ".git/".into()],
            ..Default::default()
        };
        assert!(!should_trigger_rescan(
            &PathBuf::from("target/debug/loctree"),
            &cfg
        ));
        assert!(!should_trigger_rescan(&PathBuf::from(".git/HEAD"), &cfg));
        assert!(should_trigger_rescan(&PathBuf::from("src/lib.rs"), &cfg));
    }

    #[test]
    fn should_trigger_rescan_respects_include_when_set() {
        let cfg = WatcherConfig {
            include_patterns: vec!["src/".into()],
            ..Default::default()
        };
        assert!(should_trigger_rescan(&PathBuf::from("src/lib.rs"), &cfg));
        assert!(!should_trigger_rescan(
            &PathBuf::from("scripts/build.sh"),
            &cfg
        ));
    }

    #[test]
    fn should_trigger_rescan_exclude_wins_over_include() {
        let cfg = WatcherConfig {
            include_patterns: vec!["src/".into()],
            exclude_patterns: vec!["src/generated/".into()],
            ..Default::default()
        };
        assert!(should_trigger_rescan(&PathBuf::from("src/lib.rs"), &cfg));
        assert!(!should_trigger_rescan(
            &PathBuf::from("src/generated/api.rs"),
            &cfg
        ));
    }

    #[test]
    fn scan_phase_strings_match_protocol_contract() {
        assert_eq!(ScanPhase::Scanning.as_str(), "scanning");
        assert_eq!(ScanPhase::Composing.as_str(), "composing");
        assert_eq!(ScanPhase::Done.as_str(), "done");
        assert_eq!(ScanPhase::Failed.as_str(), "failed");
    }

    #[test]
    fn scan_progress_serializes_minimal_shape() {
        let progress = ScanProgress::phase_only(ScanPhase::Scanning);
        let json = serde_json::to_value(&progress).expect("scan progress serializes");
        let obj = json.as_object().expect("scan progress is an object");
        // Optional fields with None must not appear in JSON.
        assert!(!obj.contains_key("eta_seconds"));
        assert!(!obj.contains_key("message"));
        assert_eq!(obj["phase"], json!("scanning"));
    }

    #[test]
    fn scan_progress_with_counts_serializes_real_totals() {
        let progress = ScanProgress::with_counts(
            ScanPhase::Composing,
            ScanStats {
                files_processed: 42,
                total_files: 42,
            },
        );
        let json = serde_json::to_value(&progress).expect("counted scan progress serializes");
        assert_eq!(json["phase"], json!("composing"));
        assert_eq!(json["files_processed"], json!(42));
        assert_eq!(json["total_files"], json!(42));
        assert!(json.get("eta_seconds").is_none());
        assert!(json.get("message").is_none());
    }

    #[test]
    fn scan_progress_failed_includes_message() {
        let progress = ScanProgress::failed("scan timed out");
        let json = serde_json::to_value(&progress).expect("failed scan progress serializes");
        assert_eq!(json["phase"], json!("failed"));
        assert_eq!(json["message"], json!("scan timed out"));
    }

    #[test]
    fn loctree_scan_progress_method_name_matches_contract() {
        assert_eq!(LoctreeScanProgress::METHOD, "loctree/scanProgress");
    }

    #[test]
    fn lsp_rescan_backs_off_on_enospc() {
        let t0 = Instant::now();
        let mut backoff = RescanBackoff::default();
        assert!(backoff.allow(t0));
        assert!(backoff.deferred_progress(t0).is_none());

        let enospc = std::io::Error::new(
            std::io::ErrorKind::StorageFull,
            "ENOSPC: No space left on device",
        );
        assert_eq!(
            RescanFailureReason::from_io(&enospc),
            RescanFailureReason::Enospc
        );
        #[cfg(unix)]
        {
            let raw = std::io::Error::from_raw_os_error(libc::ENOSPC);
            assert_eq!(
                RescanFailureReason::from_io(&raw),
                RescanFailureReason::Enospc
            );
            assert_eq!(
                RescanFailureReason::from_error(&raw),
                RescanFailureReason::Enospc
            );
        }

        let mut delays = Vec::new();
        let mut now = t0;
        for _ in 0..3 {
            assert!(
                backoff.allow(now),
                "rescan must be eligible when recording the next ENOSPC failure"
            );
            let delay = backoff.record_failure(now, RescanFailureReason::from_io(&enospc));
            delays.push(delay);

            let progress = backoff.failure_progress(enospc.to_string());
            assert_eq!(progress.reason.as_deref(), Some("enospc"));
            let message = progress.message.as_deref().unwrap_or_default();
            assert!(
                message.contains("enospc"),
                "failed diagnostics must name enospc, got {message:?}"
            );

            assert!(
                !backoff.allow(now),
                "immediate retry after ENOSPC must be deferred"
            );
            let deferred = backoff
                .deferred_progress(now)
                .expect("deferred diagnostic while backoff is in force");
            assert_eq!(deferred.reason.as_deref(), Some("enospc"));
            assert!(
                deferred
                    .message
                    .as_deref()
                    .is_some_and(|m| m.contains("enospc")),
                "deferred diagnostics must name enospc, got {:?}",
                deferred.message
            );
            now += delay;
        }

        assert_eq!(delays[0], RescanBackoff::BASE_DELAY);
        assert_eq!(delays[1], RescanBackoff::BASE_DELAY.saturating_mul(2));
        assert_eq!(delays[2], RescanBackoff::BASE_DELAY.saturating_mul(4));
        assert!(
            delays[1] > delays[0] && delays[2] > delays[1],
            "backoff must grow across three ENOSPC failures, got {delays:?}"
        );

        backoff.reset();
        assert!(backoff.allow(now));
        assert_eq!(backoff.consecutive_failures(), 0);
        assert!(backoff.last_reason().is_none());
        assert!(backoff.deferred_progress(now).is_none());

        let other = std::io::Error::other("permission denied");
        assert_eq!(
            RescanFailureReason::from_io(&other),
            RescanFailureReason::Other
        );
        backoff.record_failure(now, RescanFailureReason::from_io(&other));
        let other_progress = backoff.failure_progress(other.to_string());
        assert_eq!(other_progress.reason.as_deref(), Some("other"));
        assert!(
            !other_progress
                .message
                .as_deref()
                .unwrap_or_default()
                .contains("enospc"),
            "non-ENOSPC diagnostics must not be named enospc, got {:?}",
            other_progress.message
        );
    }
}
