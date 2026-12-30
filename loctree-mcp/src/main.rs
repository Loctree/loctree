//! # loctree-mcp
//!
//! Universal MCP server for loctree - works with ANY project directory.
//! Scan once, query everything. Use BEFORE reading files manually.
//!
//! ## Architecture
//!
//! - **Project-agnostic**: Each tool accepts `project` parameter
//! - **Auto-scan**: First use on a project creates snapshot automatically
//! - **Bounded cache**: The most recently used project snapshots stay in RAM
//! - **Zero config**: Just start the server, no --project needed
//!
//! ## Usage
//!
//! ```bash
//! # Standalone
//! loctree-mcp
//! ```
//!
//! 𝚅𝚒𝚋𝚎𝚌𝚛𝚊𝚏𝚝𝚎𝚍. with AI Agents by Vetcoders (c)2024-2026 LibraxisAI

use std::cell::Cell;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::Parser;
use fs4::fs_std::FileExt;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::ServerConfig;
use rmcp::{ServerHandler, ServiceExt, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, RwLock, Semaphore};
use tracing::{info, warn};

mod args;
mod auth;
mod budget;
mod http;
mod payloads;
mod security;
mod signals;

use args::{Args, Command, TransportKind};
use http::auth::AuthSettings;
use signals::{ignore_sigpipe, install_panic_hook, safe_stderr_log};

use loctree::analyzer::classify::{detect_language, detect_language_from_filename};
use loctree::analyzer::cycles::{ClassifiedCycle, find_cycles};
use loctree::analyzer::dead_parrots::{
    DeadFilterConfig, SymbolFileMatch, SymbolMatchKind, find_dead_exports,
};
use loctree::analyzer::occurrences::{
    FileScope, IndexedUniverse, LiteralScopeStats, MatchMode, OccurrenceResults, ReportOptions,
    ScanOptions, enrich_with_snapshot, scan_files_for_literal_query, scan_files_with_regex_opts,
};
use loctree::analyzer::pipelines::build_pipeline_summary;
use loctree::analyzer::root_scan::scan_results_from_snapshot;
use loctree::analyzer::route_twins::detect_route_twins;
use loctree::analyzer::search::{literal_fuzzy_suggestions, run_search};
use loctree::analyzer::suppression_inventory::{
    SilencerKind, inventory as silencer_inventory, resolve_ignore_globs,
};
use loctree::analyzer::twins::{TwinSources, twin_action};
use loctree::atlas::{
    ContextOptions, compose_context_pack_from_snapshot, materialize_context_atlas,
    render_context_markdown,
};
use loctree::body::{apply_read_limits, query_symbol_body, query_symbol_body_in_file};
use loctree::bundle_identity::{
    BundleCompatibility, BundleDiagnostic, BundleIdentity, compare_bundles, core_bundle_identity,
};
use loctree::diff::SnapshotDiff;
use loctree::focuser::{FocusConfig, HolographicFocus};
use loctree::git::{GitRepo, find_git_root};
use loctree::impact::{ImpactOptions, analyze_impact};
use loctree::metrics::top_hubs_by_importers_direct;
use loctree::query::{query_where_symbol, query_who_imports};
use loctree::repo_view::build_repo_view;
use loctree::slicer::{HolographicSlice, SliceConfig};
use loctree::snapshot::{Snapshot, normalize_roots_for_scope_compare};
use loctree::tagmap::{collect_tagmap_facts, tagmap_matches, tagmap_normalize};

// ============================================================================
// Tool Parameter Types - All tools have optional `project` parameter
// ============================================================================

/// Deserialize usize from either a number or a string (Claude Code sends strings).
mod deserialize_usize_lenient {
    use serde::{self, Deserialize, Deserializer};

    /// Accept a required count as either a JSON number or a decimal string, so a
    /// client that quotes its integers still parses instead of failing the call.
    pub fn deserialize<'de, D>(deserializer: D) -> Result<usize, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum StringOrNum {
            Num(usize),
            Str(String),
        }
        match StringOrNum::deserialize(deserializer)? {
            StringOrNum::Num(n) => Ok(n),
            StringOrNum::Str(s) => s
                .trim()
                .parse()
                .map_err(|_| serde::de::Error::custom(format!("invalid number: {s}"))),
        }
    }

    /// Same leniency for an optional count: absent stays `None`, a quoted number
    /// parses, and unparseable text is a deserialization error rather than a
    /// silent default.
    pub fn deserialize_option<'de, D>(deserializer: D) -> Result<Option<usize>, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum StringOrNum {
            Num(usize),
            Str(String),
        }

        Option::<StringOrNum>::deserialize(deserializer)?.map_or(Ok(None), |value| {
            let parsed = match value {
                StringOrNum::Num(n) => n,
                StringOrNum::Str(s) => s
                    .trim()
                    .parse()
                    .map_err(|_| serde::de::Error::custom(format!("invalid number: {s}")))?,
            };
            Ok(Some(parsed))
        })
    }
}

/// Accept `true`, `"true"`, and `1` (and the false counterparts) for flags
/// that some clients quote or send as numbers. `slim` is the documented alias.
mod deserialize_bool_lenient {
    use serde::{self, Deserialize, Deserializer};

    pub fn deserialize<'de, D>(deserializer: D) -> Result<bool, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Boolish {
            Bool(bool),
            Num(i64),
            Str(String),
        }
        match Boolish::deserialize(deserializer)? {
            Boolish::Bool(value) => Ok(value),
            Boolish::Num(value) => Ok(value != 0),
            Boolish::Str(value) => match value.trim().to_ascii_lowercase().as_str() {
                "true" | "1" | "yes" => Ok(true),
                "false" | "0" | "no" | "" => Ok(false),
                other => Err(serde::de::Error::custom(format!(
                    "invalid boolean: {other}"
                ))),
            },
        }
    }
}

/// Process-wide default project root, pinned via `--root` / `--project`.
///
/// `None` (the default — never `.set()`) keeps the long-standing universal
/// behavior: every tool's empty `project` field resolves against the server
/// cwd. Once `--root` pins this at startup, empty `project` fields resolve
/// against the pinned root instead. A per-request `project` value always
/// wins because serde only invokes [`default_project`] when the field is
/// absent.
static DEFAULT_PROJECT_ROOT: OnceLock<String> = OnceLock::new();

/// Set when `--transport http` starts. Stdio leaves this unset so an absent
/// `LOCTREE_MCP_ALLOWED_ROOTS` stays a no-op for local clients.
static HTTP_AUTHORIZED_ROOTS: OnceLock<Vec<PathBuf>> = OnceLock::new();

// No transport can authorize compiler execution for a single scan yet.
fn refuse_expand_macros(requested: bool) -> Option<String> {
    requested.then(|| {
        json_error(
            "expand_macros is disabled in MCP. Use LOCT_EXPAND_MACROS=1 with the standalone CLI on a trusted project.",
        )
    })
}

fn install_http_confinement() {
    let mut roots = Vec::new();
    if let Some(pinned) = DEFAULT_PROJECT_ROOT.get()
        && let Ok(canonical) = Path::new(pinned).canonicalize()
    {
        roots.push(canonical);
    }
    if let Some(env_roots) = allowed_project_roots() {
        for root in env_roots {
            if !roots.iter().any(|existing| existing == &root) {
                roots.push(root);
            }
        }
    }
    if roots.is_empty()
        && let Ok(cwd) = std::env::current_dir().and_then(|path| path.canonicalize())
    {
        roots.push(cwd);
    }
    let _ = HTTP_AUTHORIZED_ROOTS.set(roots);
}

fn http_authorized_roots() -> Option<&'static [PathBuf]> {
    HTTP_AUTHORIZED_ROOTS.get().map(Vec::as_slice)
}

fn aicx_async_semaphore() -> &'static std::sync::Arc<tokio::sync::Semaphore> {
    static SEM: OnceLock<std::sync::Arc<tokio::sync::Semaphore>> = OnceLock::new();
    SEM.get_or_init(|| std::sync::Arc::new(tokio::sync::Semaphore::new(2)))
}

fn aicx_warning(kind: &str, message: &str) -> serde_json::Value {
    serde_json::json!({
        "error_kind": kind,
        "message": message,
        "aicx_warning": message,
    })
}

/// Run one blocking AICX call under the shared 15s deadline.
///
/// The tokio permit is acquired before `spawn_blocking` and held by a
/// companion task until that worker finishes, including when this function
/// has already returned the timeout. A hung `aicx` therefore cannot fill the
/// blocking pool, and a retry waits for a free permit instead of stacking
/// another child.
async fn run_bounded_aicx<T, F>(work: F) -> Result<T, serde_json::Value>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, serde_json::Value> + Send + 'static,
{
    let timeout = loctree::aicx::invocation_timeout();
    let deadline = tokio::time::Instant::now() + timeout;
    let permit =
        match tokio::time::timeout_at(deadline, aicx_async_semaphore().clone().acquire_owned())
            .await
        {
            Ok(Ok(permit)) => permit,
            Ok(Err(_)) => {
                return Err(aicx_warning(
                    "aicx_semaphore_closed",
                    "AICX worker semaphore is closed",
                ));
            }
            Err(_) => {
                return Err(aicx_warning(
                    "aicx_timeout",
                    "AICX deadline exceeded before a worker permit was free",
                ));
            }
        };
    let handle = tokio::task::spawn_blocking(work);
    let (sender, receiver) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let joined = handle.await;
        drop(permit);
        let _ = sender.send(joined);
    });
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    match tokio::time::timeout(remaining, receiver).await {
        Ok(Ok(Ok(Ok(value)))) => Ok(value),
        Ok(Ok(Ok(Err(error)))) => Err(error),
        Ok(Ok(Err(error))) => Err(aicx_warning("aicx_worker_failed", &error.to_string())),
        Ok(Err(_)) => Err(aicx_warning(
            "aicx_worker_failed",
            "AICX worker dropped its result",
        )),
        Err(_) => Err(aicx_warning(
            "aicx_timeout",
            "AICX deadline exceeded; the structural result is complete and memory was omitted",
        )),
    }
}

fn path_lang_matches(path: &str, lang: &str) -> bool {
    let want = lang.trim().trim_start_matches('.').to_ascii_lowercase();
    let ext = std::path::Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let aliases: &[&str] = match want.as_str() {
        "rust" | "rs" => &["rs"],
        "python" | "py" => &["py"],
        "typescript" | "ts" => &["ts", "tsx"],
        "tsx" => &["tsx"],
        "javascript" | "js" => &["js", "jsx", "mjs", "cjs"],
        "jsx" => &["jsx"],
        "golang" | "go" => &["go"],
        "swift" => &["swift"],
        other => return ext == other,
    };
    aliases.contains(&ext.as_str())
}

fn retain_occurrence_lang(
    results: &mut loctree::analyzer::occurrences::OccurrenceResults,
    lang: Option<&str>,
) {
    let Some(lang) = lang else {
        return;
    };
    results
        .occurrences
        .retain(|hit| path_lang_matches(&hit.file, lang));
    results.total = results.occurrences.len();
    results.emitted = results.total;
    let mut files = std::collections::HashSet::new();
    for hit in &results.occurrences {
        files.insert(hit.file.as_str());
    }
    results.files_matched = files.len();
}

/// Pin the process-wide default project root. Called once at startup when
/// `--root` is provided; the path is canonicalized to an absolute form so
/// the pin matches the watch lock's canonical snapshot root. A second call
/// is silently ignored (`OnceLock::set` returns `Err`).
fn set_default_project_root(root: &str) {
    let resolved = Path::new(root)
        .canonicalize()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| root.to_string());
    let _ = DEFAULT_PROJECT_ROOT.set(resolved);
}

/// Serde default for every tool's `project` field: the `--root` pin when one
/// was set, otherwise the server's cwd resolved to an absolute path so an agent
/// with a different cwd still lands on the same tree.
fn default_project() -> String {
    // A `--root` / `--project` pin wins over cwd. Per-request `project`
    // params still override this — serde only calls us when the field is
    // absent, so universal callers are unaffected.
    if let Some(root) = DEFAULT_PROJECT_ROOT.get() {
        return root.clone();
    }
    // Normalize "." to absolute path - MCP server cwd may differ from agent cwd
    std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| ".".to_string())
}

/// Apply the caller's `file` narrowing through the shared occurrence scope
/// matcher, so MCP file filters behave identically to the CLI's.
fn path_filter_matches(path: &str, filter: &str) -> bool {
    loctree::analyzer::occurrences::path_matches_scope(path, filter)
}

/// Reduce a signature-shaped query such as `async fn find` to its trailing
/// identifier, dropping keywords, so where-symbol can retry on the bare name
/// when the full phrase finds nothing.
fn signature_symbol_anchor(query: &str) -> Option<String> {
    let mut tokens = query
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|token| !token.is_empty())
        .filter(|token| {
            !matches!(
                token.to_ascii_lowercase().as_str(),
                "async" | "fn" | "function" | "pub" | "export"
            )
        });
    tokens.next_back().map(|token| token.to_ascii_lowercase())
}

/// Test whether a match's context line contains the anchor as a whole
/// identifier — this is what lets where-symbol prefer `fn find` over the
/// substring hit `fn find_helper`.
fn context_has_identifier(context: &str, ident: &str) -> bool {
    context
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .any(|token| token.eq_ignore_ascii_case(ident))
}

/// Environment variable that holds the server tenant root allowlist.
///
/// Format: one or more absolute paths separated by the platform path
/// separator (`:` on Unix, `;` on Windows). When set, every resolved
/// project path MUST canonicalize to a location underneath one of the
/// listed roots; otherwise the request is rejected with
/// `io::ErrorKind::PermissionDenied`.
///
/// When unset, the server falls back to the historical local-trust
/// behavior — the basic structural rejections in
/// `validate_project_path` still apply (no `..`, no NUL bytes, no
/// empty input), so even the unset configuration is hardened compared
/// to the pre-validation state.
const ALLOWED_ROOTS_ENV: &str = "LOCTREE_MCP_ALLOWED_ROOTS";

/// Read and canonicalize the optional tenant-root allowlist from the
/// process environment. Returns `None` when `LOCTREE_MCP_ALLOWED_ROOTS`
/// is unset or empty. Entries that fail to canonicalize are dropped
/// (they cannot match anything anyway) but a non-empty env var with no
/// valid entries returns `Some(Vec::new())`, which causes every
/// caller-supplied path to be rejected — fail-closed by design.
fn allowed_project_roots() -> Option<Vec<PathBuf>> {
    let raw = std::env::var(ALLOWED_ROOTS_ENV).ok()?;
    if raw.trim().is_empty() {
        return None;
    }
    let roots: Vec<PathBuf> = std::env::split_paths(&raw)
        .filter(|p| !p.as_os_str().is_empty())
        .filter_map(|p| p.canonicalize().ok())
        .collect();
    Some(roots)
}

/// Lexically-validated project path — proves that the caller-supplied
/// string has passed non-emptiness, NUL-byte rejection, parent-dir
/// rejection, and (when configured) the pre-canonical allowlist gate.
/// The wrapped `PathBuf` is the cwd-joined absolute lexical form; it
/// has NOT yet been canonicalized, because validation runs before any
/// filesystem touch (e.g. tests pass non-existent paths).
///
/// The newtype exists primarily as a dataflow witness: Semgrep's
/// `tainted-path` analysis sees `PathBuf::from(input)` as a sink, so
/// the input is decomposed into per-component sanitized pushes via
/// `assemble_lexical_path` rather than handed to `PathBuf::from`
/// wholesale. Consumers must canonicalize + bound via
/// [`loctree::fs_utils::SanitizedPath`] before passing the path to
/// any `fs::*` API.
pub struct LexicallyValidatedPath(PathBuf);

impl LexicallyValidatedPath {
    /// Borrow the validated path without consuming the witness.
    pub fn as_path(&self) -> &Path {
        self.0.as_path()
    }
    /// Consume the witness and hand back the owned lexical path; the caller takes
    /// on the duty to canonicalize and re-check containment before any `fs::*` use.
    pub fn into_path_buf(self) -> PathBuf {
        self.0
    }
}

impl std::fmt::Debug for LexicallyValidatedPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("LexicallyValidatedPath")
            .field(&self.0)
            .finish()
    }
}

/// Decompose a sanitized input string into a `PathBuf` by pushing each
/// component individually. This avoids `PathBuf::from(input)` /
/// `Path::new(input)` on the raw `&str`, which `p/rust`
/// `tainted-path` flags as a path-traversal sink. Components are
/// re-validated here as a defense-in-depth — `validate_project_path`
/// already rejects `..` and NUL bytes, but reconstructing the path
/// component-by-component makes the sanitization visible to Semgrep
/// dataflow.
fn assemble_lexical_path(input: &str) -> io::Result<PathBuf> {
    let mut out = PathBuf::new();
    let mut saw_any = false;
    // Iterate over OS-level segments without ever wrapping the full
    // input string in a Path/PathBuf. `split` on the platform separator
    // keeps Windows callers working through forward slashes too;
    // backslash handling is deliberately permissive (mirrors prior
    // behavior of treating Windows-style inputs as Unix-rooted).
    for raw in input.split(['/', std::path::MAIN_SEPARATOR]) {
        if raw.is_empty() {
            // Leading "/" or doubled separators: anchor at root on first
            // empty segment, otherwise skip.
            if !saw_any {
                out.push(std::path::MAIN_SEPARATOR_STR);
                saw_any = true;
            }
            continue;
        }
        if raw == "." {
            // skip explicit current-dir markers; PathBuf would too
            continue;
        }
        if raw == ".." {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "project path contains '..' component; provide a path that does not traverse upward",
            ));
        }
        out.push(raw);
        saw_any = true;
    }
    if !saw_any {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "project path is empty after sanitization",
        ));
    }
    Ok(out)
}

/// Validate a caller-supplied project path string before any filesystem
/// touch.
///
/// # Threat model
///
/// `loctree-mcp` exposes filesystem-rooted tools (`context`, `slice`,
/// `find`, `impact`, ...) to a calling agent over the MCP wire. The
/// `project` parameter is therefore **untrusted input** in the hosted
/// posture: a hosted client, a misbehaving local agent, or a prompt
/// injection inside otherwise-trusted agent traffic can put arbitrary
/// strings into it. Without validation, `PathBuf::from(project)` would
/// happily accept `../../../etc/passwd`, `/etc/shadow`, a Windows UNC
/// path (`\\?\C:\Users\...`), or a string containing a NUL byte that
/// truncates downstream `CString` conversions.
///
/// This helper enforces, in order:
///
/// 1. **Non-empty** — `""` and whitespace-only strings are rejected
///    with `InvalidInput`. Empty strings canonicalize to the process
///    cwd, which is a silent privilege grant.
/// 2. **No NUL bytes** — embedded `\0` is rejected with `InvalidInput`.
///    NUL truncates strings in syscalls and breaks any audit trail.
/// 3. **No `..` components** — any `Component::ParentDir` in the *input*
///    is rejected with `InvalidInput`. We refuse to reason about how
///    many `..` segments are "safe"; the path stays anchored where the
///    caller wrote it. Decomposition uses [`assemble_lexical_path`] so
///    Semgrep's `tainted-path` dataflow sees the per-component
///    sanitization at the call site rather than a single
///    `PathBuf::from($INPUT)` sink.
/// 4. **Allowlist gate (optional)** — if `allowed_roots` is `Some(_)`,
///    absolute inputs that do not start with any allowed root are
///    rejected with `PermissionDenied`. The post-canonical
///    containment check (run by the caller after `.canonicalize()`,
///    via [`loctree::fs_utils::SanitizedPath`] or
///    [`enforce_allowed_root`]) catches symlink escape.
///
/// # Output
///
/// Returns a [`LexicallyValidatedPath`] wrapping the cwd-joined
/// absolute lexical form. The caller is expected to canonicalize and
/// re-assert containment via [`loctree::fs_utils::SanitizedPath`]
/// before any `fs::*` access. Returning a newtype rather than a bare
/// `PathBuf` documents the validation status at the type level.
fn validate_project_path(
    input: &str,
    allowed_roots: Option<&[PathBuf]>,
) -> io::Result<LexicallyValidatedPath> {
    if input.trim().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "project path is empty",
        ));
    }
    if input.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "project path contains NUL byte",
        ));
    }

    // Decompose and re-assemble per-component so Semgrep can see the
    // sanitization sites adjacent to PathBuf construction.
    let lexical = assemble_lexical_path(input)?;

    // Pre-canonical allowlist check for absolute inputs: catches obvious
    // `/etc/passwd`-style attempts before we touch the filesystem. The
    // authoritative check still happens post-canonicalize so symlink
    // escapes also reject.
    if let Some(roots) = allowed_roots
        && lexical.is_absolute()
        && !roots.iter().any(|root| lexical.starts_with(root))
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "project path is outside the configured allowed roots",
        ));
    }

    // Resolve relative paths against cwd here (mirrors the historical
    // behavior) so the caller can canonicalize a complete path.
    let absolute = if lexical.is_absolute() {
        lexical
    } else {
        std::env::current_dir()?.join(lexical)
    };
    Ok(LexicallyValidatedPath(absolute))
}

/// Confirm that a canonicalized project path lives under one of the
/// configured allowed roots. No-op when `allowed_roots` is `None`
/// (allowlist not configured) or contains the path. Rejects with
/// `PermissionDenied` otherwise — symlink-escape and post-resolution
/// boundary crossings end here.
fn enforce_allowed_root(canonical: &Path, allowed_roots: Option<&[PathBuf]>) -> io::Result<()> {
    let Some(roots) = allowed_roots else {
        return Ok(());
    };
    if roots.iter().any(|root| canonical.starts_with(root)) {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "project path {} resolves outside configured allowed roots",
                canonical.display()
            ),
        ))
    }
}

/// Inputs for the tools that need nothing but a project: `repo-view`.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
struct ForAiParams {
    /// Project root.
    #[serde(default = "default_project")]
    project: String,
    /// Allow non-Git roots.
    #[serde(default)]
    force_no_git: bool,
}

/// Inputs for `context` — snapshot freshness policy, the optional focus
/// (file / task / scope / changed), the AICX toggle, and the markdown
/// format plus section cursor.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
struct ContextParams {
    /// Project root.
    #[serde(default = "default_project")]
    project: String,
    /// Allow non-Git roots.
    #[serde(default)]
    force_no_git: bool,
    /// Never refresh.
    #[serde(default)]
    no_scan: bool,
    /// Reject stale snapshots.
    #[serde(default)]
    fail_stale: bool,
    /// Force scan.
    #[serde(default)]
    fresh: bool,
    /// Repo-relative path.
    #[serde(default)]
    file: Option<String>,
    #[serde(default)]
    task: Option<String>,
    /// Structural filters, e.g. path:src.
    #[serde(default, alias = "scopes")]
    scope: Vec<String>,
    /// all (AND) or any (OR).
    #[serde(default)]
    scope_mode: Option<String>,
    /// Git changes only.
    #[serde(default)]
    changed: bool,
    #[serde(default = "default_true")]
    with_aicx: bool,
    /// Overrides with_aicx.
    #[serde(default)]
    no_aicx: bool,
    /// AICX owner/repo.
    #[serde(default, alias = "aicx_bucket")]
    aicx_project: Option<String>,
    #[serde(default)]
    format: ContextFormat,
    /// Must be false.
    #[serde(default)]
    expand_macros: bool,
    /// Markdown next_section cursor.
    #[serde(default)]
    section: Option<usize>,
}

/// Response shape `context` returns: pretty JSON by default, or the paginated
/// operator-readable markdown pack.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum ContextFormat {
    #[default]
    Json,
    Markdown,
}

/// Inputs for `slice`: the target file, whether consumers are included, the
/// traversal depth, and an optional forced rescan for freshly created files.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
struct SliceParams {
    /// Project root.
    #[serde(default = "default_project")]
    project: String,
    /// Allow non-Git roots.
    #[serde(default)]
    force_no_git: bool,
    /// Single path, excludes files.
    #[serde(default)]
    file: Option<String>,
    /// Batch, excludes file.
    #[serde(default)]
    files: Option<Vec<String>>,
    /// Include importers.
    #[serde(default = "default_true")]
    consumers: bool,
    /// Overrides consumers.
    #[serde(default)]
    no_consumers: bool,
    /// Default 2.
    #[serde(
        default,
        deserialize_with = "deserialize_usize_lenient::deserialize_option"
    )]
    depth: Option<usize>,
    /// Refresh snapshot.
    #[serde(default)]
    rescan: bool,
    /// Must be false.
    #[serde(default)]
    expand_macros: bool,
}

/// Inputs for `find` across all modes. Most fields are mode-specific and
/// ignored elsewhere — the literal-mode tuning block in particular.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
struct FindParams {
    /// Totals and every matching source line, no paging or grouping.
    #[serde(default)]
    locations_only: bool,
    /// Detailed response with published fields.
    #[serde(default)]
    full: bool,
    #[serde(default)]
    with_aicx: bool,
    /// AICX owner/repo.
    #[serde(default)]
    aicx_project: Option<String>,
    /// Project root.
    #[serde(default = "default_project")]
    project: String,
    /// Allow non-Git roots.
    #[serde(default)]
    force_no_git: bool,
    /// Symbol, text or pattern.
    #[serde(default)]
    name: String,
    /// AST S-expression, otherwise an alias for name.
    #[serde(default)]
    query: Option<String>,
    /// AST paths.
    #[serde(default)]
    files: Option<Vec<String>>,
    /// cursor (name optional).
    #[serde(default)]
    preset: Option<String>,
    /// symbols (default), discover, literal (occurrences), regex, where-symbol, who-imports, tagmap or ast.
    #[serde(default)]
    mode: String,
    #[serde(
        default,
        deserialize_with = "deserialize_usize_lenient::deserialize_option"
    )]
    limit: Option<usize>,
    #[serde(default)]
    lang: Option<String>,
    #[serde(default)]
    exported_only: bool,
    #[serde(default)]
    dead_only: bool,
    #[serde(default)]
    min_score: Option<f64>,
    /// Fuzzy search only.
    #[serde(default)]
    similar: Option<String>,
    /// File or path suffix.
    #[serde(default)]
    file: Option<String>,
    /// Treat hyphens as word characters.
    #[serde(default)]
    whole_token: bool,
    #[serde(default)]
    exclude_tests: bool,
    /// Skip generated/minified hits.
    #[serde(default)]
    no_generated: bool,
    #[serde(default)]
    group_by_file: bool,
    /// Counts only (alias slim).
    #[serde(
        default,
        alias = "slim",
        deserialize_with = "deserialize_bool_lenient::deserialize"
    )]
    count_only: bool,
    /// Zero-based hit offset.
    #[serde(default, deserialize_with = "deserialize_usize_lenient::deserialize")]
    offset: usize,
    /// Must be false.
    #[serde(default)]
    expand_macros: bool,
}

impl FindParams {
    fn preview(&self) -> bool {
        !self.full && !self.count_only && !self.with_aicx && self.preset.is_none()
    }
}

const PREVIEW_LIMIT: usize = 20;

// Symbol contexts may only say "export function name". Read the declaration
// at the indexed site, never a namesake selected by another symbol lookup.
fn declaration_signature(source: &[&str], line: usize) -> Option<String> {
    let mut signature = String::new();
    let mut depth = 0i32;
    for part in source.get(line.checked_sub(1)?..)?.iter().take(16) {
        if !signature.is_empty() {
            signature.push(' ');
        }
        for c in part.trim().chars() {
            match c {
                '(' => depth += 1,
                ')' => depth -= 1,
                '{' | ';' if depth == 0 => break,
                _ => {}
            }
            signature.push(c);
            if signature.len() >= 1024 {
                break;
            }
        }
        if depth <= 0 || signature.len() >= 1024 {
            break;
        }
    }
    let signature = signature.trim();
    (!signature.is_empty()).then(|| signature.to_string())
}

// Serialize these structs directly. A JSON Value intermediary would reorder
// the fields and put the truncation signal below the source lines.
#[derive(Serialize)]
struct PreviewFile<'a> {
    file: &'a str,
    count: usize,
}

// Keep each reason next to its count. The tracked total and binary
// subtotal need no filenames. Full details retain all protected paths.
#[derive(Serialize)]
#[serde(untagged)]
enum PreviewGap<'a> {
    Count(usize),
    Named { count: usize, example: &'a str },
}

// Keep the completeness signal before any hits. A page may contain all
// known hits and still be incomplete because some inputs were skipped.
#[derive(Serialize)]
struct FindPreview<'a> {
    total: usize,
    complete: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    absence_trustworthy_for_scanned: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    absolute_absence_trustworthy: Option<bool>,
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    skipped: std::collections::BTreeMap<&'a str, PreviewGap<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    exact_definition: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    lines: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    files_matched: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    files_omitted: Option<usize>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    by_file: Vec<PreviewFile<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    scope: Option<&'a LiteralScopeStats>,
    #[serde(skip_serializing_if = "Option::is_none")]
    match_mode: Option<MatchMode>,
}

fn compact_response(tool: &str, project: &Path, preview: &impl Serialize) -> String {
    touch_activity();
    match serde_json::to_string(preview) {
        Ok(raw) => budget_tool_response(tool, Some(project), raw),
        Err(error) => json_error(error),
    }
}

/// Make room for coverage details without cutting the matched text out of
/// a source row. Symbol signatures and gap-free pages keep their usual cap.
fn preview_excerpt(context: &str, matched: Option<&str>, complete: bool) -> String {
    let line = context.trim().trim_start_matches('␉');
    let mut width = if !complete && matched.is_some() {
        64
    } else {
        180
    };
    let size = line.chars().count();
    if size <= width {
        return line.to_owned();
    }
    let mut start = 0;
    if let Some(token) = matched
        && let Some(pos) = line.find(token)
    {
        let len = token.chars().count();
        width = width.max(len).min(180);
        start = line[..pos]
            .chars()
            .count()
            .saturating_sub(width.saturating_sub(len) / 2)
            .min(size - width);
        // Prefer a nearby token boundary to starting halfway through a name.
        // Look only before the match so the match itself stays visible.
        if start > 0
            && let Some(boundary) = line[..pos]
                .chars()
                .skip(start)
                .take(8)
                .position(|c| c.is_whitespace() || c == '.')
        {
            start += boundary + 1;
        }
    }
    let mut excerpt: String = line.chars().skip(start).take(width).collect();
    if start > 0 {
        excerpt.insert(0, '…');
    }
    if start + width < size {
        if start > 0 && width == 180 {
            excerpt.pop();
        }
        excerpt.push('…');
    }
    excerpt
}

/// The tracked total includes the binary subtotal. A text answer is
/// complete only when that subtotal accounts for every known exclusion.
fn binary_only_gap(universe: &IndexedUniverse) -> Option<usize> {
    let mut binary = 0;
    let mut tracked = 0;
    for gap in &universe.exclusions {
        let Some(count) = gap.files.filter(|&n| n > 0) else {
            continue;
        };
        match gap.kind.as_str() {
            "binary" => binary += count,
            "tracked_not_scanned" => tracked += count,
            _ => return None,
        }
    }
    (binary > 0 && tracked == binary).then_some(binary)
}

// Count the complete result before bounding either dimension of the preview.
fn find_preview<'a>(
    hits: impl Iterator<Item = (&'a str, Option<usize>, &'a str, Option<&'a str>)>,
    universe: &'a IndexedUniverse,
    group: bool,
    limit: usize,
    offset: usize,
) -> FindPreview<'a> {
    let mut counts = std::collections::BTreeMap::new();
    let mut lines = Vec::new();
    let mut total = 0usize;
    for (file, line, context, matched) in hits {
        *counts.entry(file).or_insert(0usize) += 1;
        total += 1;
        if total > offset && lines.len() < limit {
            let number = line.map_or_else(|| "?".into(), |n| n.to_string());
            let text = preview_excerpt(context, matched, universe.scan_complete);
            lines.push(format!("{file}:{number}: {text}"));
        }
    }
    let truncated = total > lines.len();
    let mut examples_left = 3;
    let mut skipped = std::collections::BTreeMap::new();
    for exclusion in &universe.exclusions {
        let Some(count) = exclusion.files.filter(|&n| n > 0) else {
            continue;
        };
        let reason = match exclusion.kind.as_str() {
            "too_large" => "over 2 MiB",
            kind => kind,
        };
        let gap = if reason != "binary"
            && examples_left > 0
            && let Some(example) = exclusion.sample.first()
        {
            examples_left -= 1;
            PreviewGap::Named { count, example }
        } else {
            PreviewGap::Count(count)
        };
        skipped.insert(reason, gap);
    }
    let only_binary = binary_only_gap(universe);
    let complete =
        !truncated && ((universe.scan_complete && skipped.is_empty()) || only_binary.is_some());
    let hint = if truncated && limit > 0 && offset + lines.len() < total {
        Some(format!(
            "Next: offset={} (limit=1 for one hit)",
            offset + lines.len()
        ))
    } else if truncated {
        Some("Restart with offset=0, limit=1".into())
    } else {
        only_binary.map(|_| "complete for text".to_owned())
    };
    let files = counts.len();
    let mut by_file = Vec::new();
    if truncated || group {
        by_file.extend(
            counts
                .into_iter()
                .map(|(file, count)| PreviewFile { file, count }),
        );
        by_file.sort_by_key(|row| std::cmp::Reverse(row.count));
        by_file.truncate(if group { PREVIEW_LIMIT } else { limit.max(1) });
    }
    FindPreview {
        total,
        complete,
        truncated,
        absence_trustworthy_for_scanned: None,
        absolute_absence_trustworthy: None,
        skipped,
        hint,
        exact_definition: None,
        files_matched: (!by_file.is_empty()).then_some(files),
        files_omitted: (files > by_file.len() && !by_file.is_empty())
            .then_some(files - by_file.len()),
        by_file,
        lines,
        scope: None,
        match_mode: None,
    }
}

fn apply_find_report(hits: &mut OccurrenceResults, params: &FindParams) {
    hits.apply_report(ReportOptions {
        group_by_file: params.group_by_file,
        count_only: params.count_only,
        offset: params.offset,
        limit: params.limit,
    });
}

/// Restore whole lines from the bytes used by the scanner, before dropping
/// them. Only the first ranked hit on each line needs the full text.
fn restore_location_lines(hits: &mut OccurrenceResults, contents: &[(String, String)]) {
    use loctree::analyzer::occurrences::sanitize_context;
    hits.rank_occurrences();
    let mut sites = std::collections::HashMap::<_, std::collections::HashMap<_, _>>::new();
    for hit in &mut hits.occurrences {
        sites
            .entry(hit.file.as_str())
            .or_default()
            .entry(hit.line)
            .or_insert(&mut hit.context);
    }
    for (file, source) in contents {
        let Some(mut rows) = sites.remove(file.as_str()) else {
            continue;
        };
        for (index, line) in source.lines().enumerate() {
            if let Some(context) = rows.remove(&(index + 1)) {
                *context = sanitize_context(line.trim()).into_owned();
            }
            if rows.is_empty() {
                break;
            }
        }
    }
}

fn location_list(hits: &OccurrenceResults) -> String {
    use std::fmt::Write as _;
    let mut counts = std::collections::HashMap::new();
    let mut files = BTreeSet::new();
    for hit in &hits.occurrences {
        files.insert(&hit.file);
        *counts.entry((&hit.file, hit.line)).or_insert(0usize) += 1;
    }
    let mut text = format!(
        "{} hits on {} lines in {} files",
        hits.total,
        counts.len(),
        files.len()
    );
    let only_binary = binary_only_gap(&hits.universe);
    if let Some(count) = only_binary {
        let noun = if count == 1 { "file" } else { "files" };
        let _ = write!(
            text,
            "; complete for text; {count} binary {noun} not searched"
        );
    } else if hits.universe.scan_complete {
        text.push_str("; complete");
    } else {
        text.push_str("; incomplete");
    }
    for gap in &hits.universe.exclusions {
        let Some(count) = gap.files.filter(|&n| n > 0) else {
            continue;
        };
        if gap.kind == "tracked_not_scanned" || (only_binary.is_some() && gap.kind == "binary") {
            continue;
        }
        let _ = write!(
            text,
            "; {} {count} files ({}): {}",
            if gap.is_read_failure() {
                "could not read"
            } else {
                "not searched on purpose"
            },
            gap.reason,
            gap.sample
                .iter()
                .map(|p| loctree::analyzer::occurrences::sanitize_context(p))
                .collect::<Vec<_>>()
                .join(", ")
        );
        if count > gap.sample.len() {
            let _ = write!(text, " and {} more", count - gap.sample.len());
        }
    }
    text.push('\n');
    for hit in &hits.occurrences {
        let Some(count) = counts.remove(&(&hit.file, hit.line)) else {
            continue;
        };
        let _ = write!(
            text,
            "{}:{}: {}",
            loctree::analyzer::occurrences::sanitize_context(&hit.file),
            hit.line,
            hit.context.trim()
        );
        if count > 1 {
            let _ = write!(text, " x{count}");
        }
        text.push('\n');
    }
    text
}

fn occurrence_preview(project: &Path, hits: &mut OccurrenceResults, params: &FindParams) -> String {
    if !params.locations_only {
        hits.rank_occurrences();
    }
    let limit = params.limit.unwrap_or(PREVIEW_LIMIT).min(PREVIEW_LIMIT);
    let offset = params.offset.min(hits.total);
    if params.locations_only {
        let text = location_list(hits);
        let budget = context_markdown_budget();
        if text.chars().count() <= budget {
            return text;
        }
        let header = text.lines().next().unwrap_or_default();
        return match payloads::write_locations(project, &text) {
            Ok(path) => format!("{header}; full list saved to {}", path.display()),
            Err(error) => format!("{header}; rows omitted, cannot save full list: {error}"),
        };
    }
    let mut preview = find_preview(
        hits.occurrences.iter().map(|hit| {
            (
                hit.file.as_str(),
                Some(hit.line),
                hit.context.as_str(),
                Some(hit.matched_text.as_str()),
            )
        }),
        &hits.universe,
        params.group_by_file,
        limit,
        offset,
    );
    preview.complete = !preview.truncated && hits.universe.scan_complete;
    preview.absence_trustworthy_for_scanned = Some(hits.universe.searched_complete());
    preview.absolute_absence_trustworthy = Some(false);
    if preview.truncated {
        preview.scope = hits.scope.as_ref();
        if !matches!(hits.match_mode, MatchMode::Regex) {
            preview.match_mode = Some(hits.match_mode);
        }
    }
    compact_response("find", project, &preview)
}

/// Inputs for `impact`: the file whose blast radius is wanted, and how far up
/// the reverse-dependency graph to walk.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
struct ImpactParams {
    /// Omit dependency chains.
    #[serde(default)]
    compact: bool,
    /// Project root.
    #[serde(default = "default_project")]
    project: String,
    /// Allow non-Git roots.
    #[serde(default)]
    force_no_git: bool,
    /// Repo-relative path.
    file: String,
    #[serde(
        default,
        deserialize_with = "deserialize_usize_lenient::deserialize_option"
    )]
    depth: Option<usize>,
}

/// Inputs for `body`: the symbol to resolve, an optional file to disambiguate
/// duplicate definitions, and the per-body line cap.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
struct BodyParams {
    /// Project root.
    #[serde(default = "default_project")]
    project: String,
    /// Allow non-Git roots.
    #[serde(default)]
    force_no_git: bool,
    symbol: String,
    /// Path suffix to disambiguate.
    #[serde(default)]
    file: Option<String>,
    /// Lines per body.
    #[serde(
        default,
        deserialize_with = "deserialize_usize_lenient::deserialize_option"
    )]
    line_cap: Option<usize>,
    /// Characters per body.
    #[serde(
        default,
        deserialize_with = "deserialize_usize_lenient::deserialize_option"
    )]
    max_chars: Option<usize>,
    /// Incompatible with max_chars.
    #[serde(default)]
    no_limit: bool,
    /// Refresh snapshot.
    #[serde(default)]
    rescan: bool,
    /// Must be false.
    #[serde(default)]
    expand_macros: bool,
}

/// Inputs for `diff`: the git ref to use as the comparison base, and whether
/// generated or vendored exports count as changes.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
struct DiffParams {
    #[serde(default)]
    with_aicx: bool,
    /// AICX owner/repo.
    #[serde(default)]
    aicx_project: Option<String>,
    /// Project root.
    #[serde(default = "default_project")]
    project: String,
    /// Allow non-Git roots.
    #[serde(default)]
    force_no_git: bool,
    /// Base ref or snapshot.
    since: String,
    /// Target ref or snapshot (default working tree).
    #[serde(default)]
    to: Option<String>,
    /// Include generated and vendor exports.
    #[serde(default)]
    include_artifacts: bool,
}

/// Example items per prism section when the caller does not say — eight, enough
/// to read a band without flooding the response.
fn default_prism_limit() -> usize {
    8
}

/// Inputs for `prism`: the two-or-more task framings to score against each
/// other, plus the AICX overlay controls and per-section example cap.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
struct PrismParams {
    /// Project root.
    #[serde(default = "default_project")]
    project: String,
    /// Allow non-Git roots.
    #[serde(default)]
    force_no_git: bool,
    /// Two or more distinct phrasings.
    #[serde(default, alias = "tasks")]
    task: Vec<String>,
    #[serde(default = "default_true")]
    with_aicx: bool,
    /// Overrides with_aicx.
    #[serde(default)]
    no_aicx: bool,
    /// AICX owner/repo.
    #[serde(default)]
    aicx_project: Option<String>,
    /// Examples per section.
    #[serde(
        default = "default_prism_limit",
        deserialize_with = "deserialize_usize_lenient::deserialize"
    )]
    limit: usize,
}

/// Serde default for opt-out booleans such as `consumers` and `with_aicx`,
/// which are on unless the caller turns them off.
fn default_true() -> bool {
    true
}

/// Read the literal-scan universe off disk: every snapshot file plus the tracked
/// non-AST config/infra text files (`*.conf`, `Caddyfile*`, `*.plist`, ...) that
/// no analyzer indexes. Mirrors the CLI seam
/// (`handlers/occurrences.rs::read_literal_contents`) so a literal query returns
/// the same hits over MCP and over the CLI. Unreadable files are skipped.
fn read_literal_universe_contents(
    snapshot: &Snapshot,
    base: &std::path::Path,
) -> loctree::text_universe::TextSupplement {
    let mut coverage = loctree::text_universe::TrackedCoverage::default();
    let mut contents: Vec<_> = snapshot
        .files
        .iter()
        .filter_map(|file| {
            let path = base.join(&file.path);
            coverage
                .read_indexed(&file.path, &path, &[base])
                .map(|text| (file.path.clone(), text))
        })
        .collect();
    let indexed = snapshot
        .files
        .iter()
        .map(|file| {
            file.path
                .replace('\\', "/")
                .trim_start_matches("./")
                .to_owned()
        })
        .collect();
    let mut supplement =
        loctree::text_universe::read_text_supplement_with_coverage(base, &indexed, coverage);
    supplement.coverage.record_snapshot_private_paths(snapshot);
    contents.append(&mut supplement.contents);
    supplement.contents = contents;
    supplement
}

fn in_find_scope(path: &str, params: &FindParams) -> bool {
    params
        .lang
        .as_deref()
        .is_none_or(|lang| path_lang_matches(path, lang))
        && (!params.exclude_tests || !loctree::analyzer::occurrences::is_search_test_path(path))
        && params
            .file
            .as_deref()
            .is_none_or(|filter| path_filter_matches(path, filter))
}

/// Run the literal occurrence scan over a snapshot's files, reading raw bytes
/// from disk relative to `base`.
///
/// This is the MCP surface of the literal truth layer. It deliberately
/// reuses [`loctree::analyzer::occurrences::scan_files_for_literal_query`] — the
/// *same* multi-literal-aware scanner path `loct occurrences` /
/// `loct find --literal` use — so MCP results are byte-for-byte identical to
/// the CLI for the same snapshot (including agent `A|B` OR expansion). There
/// is no second scanner here; only the file-enumeration glue is mirrored from
/// the CLI handler
/// (`loctree-rs/src/cli/dispatch/handlers/occurrences.rs::read_snapshot_contents`),
/// keeping the file set and the bytes read identical across surfaces.
fn scan_literal_occurrences(
    snapshot: &Snapshot,
    base: &std::path::Path,
    ident: &str,
    opts: ScanOptions,
    params: &FindParams,
) -> OccurrenceResults {
    let scope = FileScope {
        file: params.file.as_deref(),
    };
    let input = read_literal_universe_contents(snapshot, base);
    let borrowed = input
        .contents
        .iter()
        .map(|(p, c)| (p.as_str(), c.as_str()))
        .collect::<Vec<_>>();
    let mut results = scan_files_for_literal_query(&borrowed, ident, opts, scope);
    if opts.no_generated {
        let snapshot_generated: std::collections::HashSet<&str> = snapshot
            .files
            .iter()
            .filter(|f| f.is_generated)
            .map(|f| f.path.as_str())
            .collect();
        if !snapshot_generated.is_empty() {
            let mut kept = Vec::new();
            let mut newly_skipped = 0;
            for occ in results.occurrences.drain(..) {
                if snapshot_generated.contains(occ.file.as_str()) {
                    newly_skipped += 1;
                } else {
                    kept.push(occ);
                }
            }
            if newly_skipped > 0 {
                if let Some(ref mut n) = results.generated_skipped {
                    *n += newly_skipped;
                }
                results.occurrences = kept;
                results.total = results.occurrences.len();
                results.emitted = results.total;
                let mut seen = std::collections::BTreeSet::new();
                for occ in &results.occurrences {
                    seen.insert(occ.file.clone());
                }
                results.files_matched = seen.len();
                results.refresh_coverage_line();
            } else {
                results.occurrences = kept;
            }
        }
    }
    // MCP parity: the CLI handler (`handle_occurrences_command` /
    // `handle_find_literal_command` in
    // `loctree-rs/src/cli/dispatch/handlers/occurrences.rs`) always enriches
    // its scan against the snapshot before returning, so `find` literal hits
    // carry `resolved_definition` / `enclosing_symbol` / `enclosing_facts`
    // just like the CLI does. Run last, against the FINAL (post
    // `no_generated`-filter) occurrence list, so every rollup this computes
    // (role_summary, hit_shape, file_context, namesakes) matches what MCP
    // actually returns.
    enrich_with_snapshot(&mut results, snapshot);
    if params.locations_only {
        restore_location_lines(&mut results, &input.contents);
    }
    loctree::text_universe::TrackedCoverage::record_snapshot_nested_repositories(
        snapshot,
        &mut results,
        scope,
    );
    input
        .coverage
        .apply_to_text(&mut results, |path| in_find_scope(path, params), false);
    results
}

/// Regex counterpart to the literal scan: compile the caller's pattern, read
/// every snapshot file off disk, and report matches with the same coverage
/// accounting the CLI produces. An invalid pattern surfaces as a scan error, not
/// a panic.
fn scan_regex_occurrences(
    snapshot: &Snapshot,
    base: &Path,
    pattern: &str,
    opts: ScanOptions,
    params: &FindParams,
) -> Result<OccurrenceResults, regex::Error> {
    let re = regex::Regex::new(pattern)?;
    let scope = FileScope {
        file: params.file.as_deref(),
    };
    let input = read_literal_universe_contents(snapshot, base);
    let borrowed = input
        .contents
        .iter()
        .map(|(path, body)| (path.as_str(), body.as_str()))
        .collect::<Vec<_>>();
    let mut matches = scan_files_with_regex_opts(borrowed, &re, scope, opts);
    if opts.no_generated {
        let snapshot_generated: std::collections::HashSet<&str> = snapshot
            .files
            .iter()
            .filter(|f| f.is_generated)
            .map(|f| f.path.as_str())
            .collect();
        if !snapshot_generated.is_empty() {
            let mut kept = Vec::new();
            let mut newly_skipped = 0;
            for occ in matches.occurrences.drain(..) {
                if snapshot_generated.contains(occ.file.as_str()) {
                    newly_skipped += 1;
                } else {
                    kept.push(occ);
                }
            }
            if newly_skipped > 0 {
                if let Some(ref mut n) = matches.generated_skipped {
                    *n += newly_skipped;
                }
                matches.occurrences = kept;
                matches.total = matches.occurrences.len();
                matches.emitted = matches.total;
                let mut seen = std::collections::BTreeSet::new();
                for occ in &matches.occurrences {
                    seen.insert(occ.file.clone());
                }
                matches.files_matched = seen.len();
                matches.refresh_coverage_line();
            } else {
                matches.occurrences = kept;
            }
        }
    }
    // Intentionally NO enrich_with_snapshot here: `handle_occurrences_regex`
    // in `loctree-rs/src/cli/dispatch/handlers/occurrences.rs` documents why
    // — "a regex pattern is not a symbol name, so symbol resolution against
    // it would be meaningless. Matches stay raw-text truth." MCP parity with
    // the CLI means matching THAT invariant too, not just the literal path's
    // enrichment; see the final report for this deliberate deviation from a
    // literal reading of the MCP-parity finding, which named this function
    // alongside the literal one.
    if params.locations_only {
        restore_location_lines(&mut matches, &input.contents);
    }
    loctree::text_universe::TrackedCoverage::record_snapshot_nested_repositories(
        snapshot,
        &mut matches,
        scope,
    );
    input
        .coverage
        .apply_to_text(&mut matches, |path| in_find_scope(path, params), false);
    Ok(matches)
}

/// Freshness policy carried into every `get_snapshot` call: refuse to scan,
/// refuse a stale snapshot, force a rescan, and whether a non-git root is
/// acceptable.
#[derive(Debug, Clone, Copy, Default)]
struct SnapshotLoadOptions {
    no_scan: bool,
    fail_stale: bool,
    fresh: bool,
    force_no_git: bool,
}

impl SnapshotLoadOptions {
    /// Lift the four freshness flags off `context`'s parameters, keeping the
    /// policy in one place instead of re-deriving it at each call site.
    fn from_context(params: &ContextParams) -> Self {
        Self {
            no_scan: params.no_scan,
            fail_stale: params.fail_stale,
            fresh: params.fresh,
            force_no_git: params.force_no_git,
        }
    }
}

/// Render a failure as `{"error": "…"}` so a tool that fails still returns
/// parseable JSON rather than a bare string the client cannot deserialize.
fn json_error(err: impl std::fmt::Display) -> String {
    touch_activity();
    serde_json::json!({ "error": err.to_string() }).to_string()
}

/// Environment override for the per-call deadline applied to `context()`.
///
/// Defaults to 90s — short enough that the loctree-mcp server returns a
/// structured `deadline_exceeded` payload before the typical MCP client-side
/// 120s timeout fires, giving operators an actionable hint rather than a
/// silent kill. Set to a higher value for very large monorepos where the
/// initial fresh scan legitimately needs more time.
const CONTEXT_DEADLINE_ENV: &str = "LOCT_MCP_CONTEXT_DEADLINE_SECS";

/// Resolve the per-call `context` deadline from the environment, falling back
/// to 90s. Zero and unparseable values fall back too, so a typo cannot disable
/// the deadline.
fn context_deadline() -> std::time::Duration {
    context_deadline_from_value(std::env::var(CONTEXT_DEADLINE_ENV).ok().as_deref())
}

fn context_deadline_from_value(value: Option<&str>) -> std::time::Duration {
    let secs = value
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(90);
    std::time::Duration::from_secs(secs)
}

/// Limit the Markdown body to leave room for JSON escaping and metadata.
/// Follow `next_section` to retrieve additional sections.
const CONTEXT_MARKDOWN_BUDGET_ENV: &str = "LOCT_MCP_CONTEXT_MAX_CHARS";
/// Default body budget in characters — roughly half the observed MCP token
/// ceiling once JSON escaping is accounted for.
const CONTEXT_MARKDOWN_BUDGET_DEFAULT: usize = 38_000;

/// Resolve the response character budget from the environment. Values under
/// 2,000 are rejected because a tiny budget would shred the pack into pages too
/// small to be useful.
fn context_markdown_budget() -> usize {
    context_markdown_budget_from_value(std::env::var(CONTEXT_MARKDOWN_BUDGET_ENV).ok().as_deref())
}

fn context_markdown_budget_from_value(value: Option<&str>) -> usize {
    value
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|n| *n >= 2_000)
        .unwrap_or(CONTEXT_MARKDOWN_BUDGET_DEFAULT)
}

/// Protocol tag on the marker object emitted when a tool response is capped, so
/// a client can recognize the truncation envelope by schema rather than prose.
const MCP_RESPONSE_BUDGET_PROTOCOL: &str = "loctree.mcp.response_budget.v1";

/// Maximum symbol definitions with bounded source previews included in `find`
/// (`mode="symbols"` / `"discover"`).
const FIND_DEFINITIONS_CAP: usize = 5;
/// Maximum source lines per definition preview in `find`.
const FIND_DEFINITION_LINE_CAP: usize = 25;
/// Maximum source characters per definition preview in `find`.
const FIND_DEFINITION_CHAR_CAP: usize = 4_000;

/// Resolve `(symbol_name, kind)` for a definition site from the snapshot.
fn resolve_definition_metadata(
    snapshot: &Snapshot,
    file: &str,
    start_line: usize,
) -> Option<(String, String)> {
    let analysis = snapshot.files.iter().find(|f| f.path == file)?;
    if let Some(exp) = analysis.exports.iter().find(|e| e.line == Some(start_line)) {
        return Some((exp.name.clone(), exp.kind.clone()));
    }
    if let Some(local) = analysis
        .local_symbols
        .iter()
        .find(|l| l.line == Some(start_line))
    {
        return Some((local.name.clone(), local.kind.clone()));
    }
    if let Some(method) = analysis
        .impl_methods
        .iter()
        .find(|m| m.line == Some(start_line))
    {
        return Some((method.name.clone(), "method".to_string()));
    }
    None
}

/// Extract compact, bounded definition previews for `find` (`mode="symbols"` /
/// `"discover"`), matching CLI `loct find` source-first context without
/// overflowing JSON.
fn extract_find_definitions(
    project: &Path,
    snapshot: &Snapshot,
    query: &str,
    search_files: &[loctree::types::FileAnalysis],
    filtered_symbol_files: &[&SymbolFileMatch],
    file_filter: Option<&str>,
) -> (Vec<serde_json::Value>, usize) {
    let allowed_files: HashSet<&str> = search_files.iter().map(|f| f.path.as_str()).collect();
    let mut body_result = query_symbol_body_in_file(
        project,
        snapshot,
        query,
        Some(FIND_DEFINITION_LINE_CAP),
        file_filter,
    );
    body_result
        .bodies
        .retain(|body| allowed_files.contains(body.file.as_str()));

    if body_result.bodies.is_empty() && !filtered_symbol_files.is_empty() {
        let mut candidate_symbols: Vec<String> = Vec::new();
        for file_match in filtered_symbol_files {
            for m in &file_match.matches {
                if !m.is_definition {
                    continue;
                }
                let Some(sym) = loctree::analyzer::search::symbol_token_from_context(&m.context)
                else {
                    continue;
                };
                if !candidate_symbols.iter().any(|existing| existing == sym) {
                    candidate_symbols.push(sym.to_string());
                    if candidate_symbols.len() >= FIND_DEFINITIONS_CAP {
                        break;
                    }
                }
            }
            if candidate_symbols.len() >= FIND_DEFINITIONS_CAP {
                break;
            }
        }
        if !candidate_symbols.is_empty() {
            let candidate_query = candidate_symbols.join("|");
            body_result = query_symbol_body_in_file(
                project,
                snapshot,
                &candidate_query,
                Some(FIND_DEFINITION_LINE_CAP),
                file_filter,
            );
            body_result
                .bodies
                .retain(|body| allowed_files.contains(body.file.as_str()));
        }
    }

    let total_definitions = body_result.bodies.len();
    body_result.bodies.truncate(FIND_DEFINITIONS_CAP);
    let _ = apply_read_limits(
        &mut body_result.bodies,
        Some(FIND_DEFINITION_CHAR_CAP),
        false,
    );

    let definitions = body_result
        .bodies
        .into_iter()
        .map(|body| {
            let (symbol_name, kind) =
                resolve_definition_metadata(snapshot, &body.file, body.start_line)
                    .unwrap_or_else(|| (body.symbol.clone(), "definition".to_string()));
            serde_json::json!({
                "symbol": symbol_name,
                "file": body.file,
                "line": body.start_line,
                "end_line": body.end_line,
                "kind": kind,
                "language": body.language,
                "total_lines": body.total_lines,
                "truncated": body.truncated,
                "extent": body.extent,
                "source": body.source,
            })
        })
        .collect();

    (definitions, total_definitions)
}

/// Run optional decision retrieval off the asynchronous MCP executor.
async fn find_memory(
    snapshot: Arc<ServedSnapshot>,
    params: &FindParams,
    preset: Option<loctree::analyzer::cursor_surface::FindPreset>,
    symbols: Vec<String>,
) -> Option<loctree::analyzer::search::FindMemory> {
    if !params.with_aicx {
        return None;
    }
    let query = preset.map_or_else(
        || params.name.clone(),
        |preset| preset.history_query().to_owned(),
    );
    let cli_project = params.aicx_project.clone();
    match run_bounded_aicx(move || {
        loctree::analyzer::search::resolve_find_memory(&query, &snapshot, cli_project, &symbols)
            .map_err(|error| loctree::analyzer::search::aicx_memory_error(&error))
    })
    .await
    {
        Ok(memory) => Some(Ok(memory)),
        Err(error) => Some(Err(error)),
    }
}

/// Pretty-print a tool result and put it through the response budget. Every
/// general tool returns through here. Explicit body reads instead honor their
/// caller-selected limits and monster-line opt-in without this implicit cap.
fn tool_json_response(tool: &str, project: Option<&Path>, value: serde_json::Value) -> String {
    touch_activity();
    if tool == "slice" || tool == "focus" {
        let budget = context_markdown_budget();
        let fit = budget::prioritize(value, budget);
        if fit.must_spill {
            return match serde_json::to_string_pretty(&fit.value) {
                Ok(raw) => budget_graph_spill(tool, project, &raw, budget, &fit.counts),
                Err(error) => format!("Serialization error: {error}"),
            };
        }
        return match serde_json::to_string_pretty(&fit.value) {
            Ok(raw) => budget_tool_response(tool, project, raw),
            Err(error) => format!("Serialization error: {error}"),
        };
    }
    match serde_json::to_string_pretty(&value) {
        Ok(raw) => budget_tool_response(tool, project, raw),
        Err(e) => format!("Serialization error: {e}"),
    }
}

/// Return the payload untouched when it fits the budget; otherwise spill the
/// full text to a sibling artifact and return a marker pointing at it. The
/// response is capped before the MCP harness would reject it outright.
fn budget_tool_response(tool: &str, project: Option<&Path>, raw: String) -> String {
    let budget = context_markdown_budget();
    if raw.chars().count() <= budget {
        return raw;
    }

    match write_full_tool_payload(tool, project, &raw) {
        Ok(artifact_path) => budget_marker_response(tool, &raw, budget, Some(artifact_path), None),
        Err(e) => budget_marker_response(tool, &raw, budget, None, Some(e.to_string())),
    }
}

/// Spill the uncapped payload outside the repository.
///
/// The file lives under `checkout_dir(project)/mcp-payloads` (or the user
/// cache when no project is known), mode `0600`, named by tool and digest.
fn write_full_tool_payload(tool: &str, project: Option<&Path>, raw: &str) -> io::Result<PathBuf> {
    payloads::write_full_tool_payload(tool, project, raw)
}

/// Lossless spill for a graph document whose mandatory sections exceed the cap.
///
/// The preview is null. The continuation is the artifact path plus the
/// `{kept, total}` counts. The marker never contains a cut JSON object.
fn budget_graph_spill(
    tool: &str,
    project: Option<&Path>,
    raw: &str,
    budget: usize,
    counts: &serde_json::Map<String, serde_json::Value>,
) -> String {
    let artifact = write_full_tool_payload(tool, project, raw);
    let artifact_path = artifact.as_ref().ok();
    let marker = serde_json::json!({
        "protocol": MCP_RESPONSE_BUDGET_PROTOCOL,
        "tool": tool,
        "status": "truncated_for_mcp_token_budget",
        "budget_chars": budget,
        "original_chars": raw.chars().count(),
        "original_bytes": raw.len(),
        "original_sha256": full_markdown_sha256(raw),
        "marker": "Mandatory graph sections exceed the budget. Full unmodified payload is the continuation; nothing was cut mid-object.",
        "full_payload": artifact_path.map(|path| serde_json::json!({
            "path": path.display().to_string(),
            "bytes": raw.len(),
            "sha256": full_markdown_sha256(raw)
        })),
        "artifact_error": artifact.as_ref().err().map(|error| error.to_string()),
        "continuation": {
            "kind": "full_payload_artifact",
            "lossless": true,
            "path": artifact_path.map(|path| path.display().to_string())
        },
        "budget": { "sections": counts },
        "payload_preview": null,
        "preview_truncated": false
    });
    serde_json::to_string_pretty(&marker)
        .unwrap_or_else(|error| format!("Serialization error: {error}"))
}

/// Build the truncation envelope: original size and digest, the artifact
/// pointer, and a payload preview. The preview is halved repeatedly until the
/// rendered marker itself fits the budget, so the escape hatch can never
/// overflow the cap it exists to respect.
fn budget_marker_response(
    tool: &str,
    raw: &str,
    budget: usize,
    artifact_path: Option<PathBuf>,
    artifact_error: Option<String>,
) -> String {
    let mut preview_budget = budget.saturating_sub(1_800).max(256);
    let mut marker = serde_json::json!({
        "protocol": MCP_RESPONSE_BUDGET_PROTOCOL,
        "tool": tool,
        "status": "truncated_for_mcp_token_budget",
        "budget_chars": budget,
        "original_chars": raw.chars().count(),
        "original_bytes": raw.len(),
        "original_sha256": full_markdown_sha256(raw),
        "marker": "Full unmodified payload written to sibling artifact; response body was capped before MCP harness rejection.",
        "full_payload": artifact_path.as_ref().map(|path| serde_json::json!({
            "path": path.display().to_string(),
            "bytes": raw.len(),
            "sha256": full_markdown_sha256(raw)
        })),
        "artifact_error": artifact_error,
        "continuation": {
            "kind": "full_payload_artifact",
            "path": artifact_path.as_ref().map(|path| path.display().to_string())
        },
        "payload_preview": truncate_chars(raw, preview_budget),
        "preview_truncated": true
    });

    loop {
        let rendered = serde_json::to_string_pretty(&marker)
            .unwrap_or_else(|e| format!("Serialization error: {e}"));
        if rendered.chars().count() <= budget || preview_budget == 0 {
            return rendered;
        }
        preview_budget /= 2;
        if let Some(obj) = marker.as_object_mut() {
            obj.insert(
                "payload_preview".to_string(),
                serde_json::Value::String(truncate_chars(raw, preview_budget)),
            );
        }
    }
}

/// Cut a string to at most `max_chars` characters on a char boundary, so a
/// preview never splits a multi-byte codepoint.
fn truncate_chars(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        return value.to_string();
    }
    value.chars().take(max_chars).collect::<String>()
}

/// One top-level `## ` section of the rendered ContextPack markdown.
struct MarkdownSection {
    /// Section title (the `## …` line, trimmed of the leading `## `), or
    /// `"Overview"` for the leading title block before the first `## `.
    title: String,
    /// Full section text including its own `## ` heading line and trailing
    /// blank lines, ready to concatenate.
    body: String,
}

/// A single paginated markdown page plus the cursor metadata an agent needs to
/// keep reading without overflowing the MCP token cap.
struct MarkdownPage {
    /// The markdown to emit in this response (already within budget).
    markdown: String,
    /// True when the pack was split (i.e. the caller did not receive the whole
    /// pack in one response).
    paginated: bool,
    /// Zero-based index of the first section included in this page.
    section_start: usize,
    /// Number of sections included in this page.
    sections_emitted: usize,
    /// Total number of top-level sections in the pack.
    total_sections: usize,
    /// Cursor to pass back as `section` to fetch the next page, or `None` at
    /// the end of the pack.
    next_section: Option<usize>,
    /// Titles of every top-level section, in order — a compact table of
    /// contents so an agent can see the whole map and jump the cursor.
    section_titles: Vec<String>,
}

/// Split rendered ContextPack markdown into its top-level `## ` sections. The
/// leading title block (everything before the first `## `) becomes the first
/// section titled `"Overview"`; if the document has no `## ` headers the whole
/// document is returned as a single `"Overview"` section.
fn split_markdown_sections(full: &str) -> Vec<MarkdownSection> {
    let mut sections: Vec<MarkdownSection> = Vec::new();
    let mut current_title = "Overview".to_string();
    let mut current_body = String::new();

    for line in full.split_inclusive('\n') {
        let is_h2 = {
            let trimmed = line.trim_end_matches('\n');
            trimmed.starts_with("## ") && !trimmed.starts_with("### ")
        };
        if is_h2 {
            // Close the section in progress (skip an empty synthetic preamble).
            if !current_body.trim().is_empty() {
                sections.push(MarkdownSection {
                    title: std::mem::take(&mut current_title),
                    body: std::mem::take(&mut current_body),
                });
            } else {
                current_body.clear();
            }
            current_title = line
                .trim_end_matches('\n')
                .trim_start_matches("## ")
                .trim()
                .to_string();
        }
        current_body.push_str(line);
    }
    if !current_body.trim().is_empty() {
        sections.push(MarkdownSection {
            title: current_title,
            body: current_body,
        });
    }
    if sections.is_empty() {
        sections.push(MarkdownSection {
            title: "Overview".to_string(),
            body: full.to_string(),
        });
    }
    sections
}

/// Paginate rendered ContextPack markdown into top-level `## ` sections via
/// the `next_section` cursor without truncating any section body.
///
/// - `section == None` and the whole pack fits `budget` → return it unchanged
///   (backward-compatible whole-pack response; no pagination).
/// - otherwise → pack as many consecutive top-level `## ` sections as fit
///   `budget`, starting at the requested cursor (default 0), always emitting
///   at least one complete section, and hand back the cursor to the next
///   un-emitted section.
fn paginate_context_markdown(full: &str, section: Option<usize>, budget: usize) -> MarkdownPage {
    let sections = split_markdown_sections(full);
    let total = sections.len();
    let section_titles: Vec<String> = sections.iter().map(|s| s.title.clone()).collect();

    if section.is_none() && full.len() <= budget {
        return MarkdownPage {
            markdown: full.to_string(),
            paginated: false,
            section_start: 0,
            sections_emitted: total,
            total_sections: total,
            next_section: None,
            section_titles,
        };
    }

    let start = section.unwrap_or(0).min(total.saturating_sub(1));
    let mut markdown = String::new();
    let mut emitted = 0usize;
    let mut idx = start;
    while idx < total {
        let body = &sections[idx].body;
        if emitted == 0 {
            // Always emit the first section intact without chopping content.
            markdown.push_str(body);
            emitted += 1;
            idx += 1;
            continue;
        }
        if markdown.len() + body.len() > budget {
            break;
        }
        markdown.push_str(body);
        emitted += 1;
        idx += 1;
    }

    let next_section = if idx < total { Some(idx) } else { None };
    MarkdownPage {
        markdown,
        paginated: true,
        section_start: start,
        sections_emitted: emitted,
        total_sections: total,
        next_section,
        section_titles,
    }
}

/// Structured response returned when `context()` exceeds the server-side
/// deadline. Stays under the typical 120s MCP client timeout so the client
/// receives a real JSON payload instead of an "MCP timed out" wrapper.
fn deadline_exceeded_response(deadline: std::time::Duration) -> String {
    let session_id = format!(
        "ctx_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    );
    let payload = serde_json::json!({
        "protocol": "loctree.context_atlas.v1",
        "session": session_id,
        "status": "error",
        "error": "deadline_exceeded",
        "deadline_secs": deadline.as_secs(),
        "hint": "Context composition exceeded LOCT_MCP_CONTEXT_DEADLINE_SECS. \
                Try (a) context(no_scan=true) to use cached snapshot, \
                (b) repo-view/focus/slice for narrower views, \
                (c) raise LOCT_MCP_CONTEXT_DEADLINE_SECS for very large monorepos."
    });
    serde_json::to_string_pretty(&payload)
        .unwrap_or_else(|_| r#"{"error":"deadline_exceeded"}"#.to_string())
}

/// SHA-256 hex of the full rendered ContextPack markdown. Stamped into the
/// `receipt.full_context` accounting so a client that walks the pagination
/// cursor can prove it reconstructed the whole pack — completeness is checked
/// off by the receipt, never by trusting a single (possibly partial) response.
fn full_markdown_sha256(markdown: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(markdown.as_bytes());
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Inputs for `tree`, mirroring the CLI's traversal and filtering flags:
/// depth, path prefixes, regex match, top/summary ranking, and the hidden /
/// ignored / artifact toggles.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
struct TreeParams {
    /// Project root.
    #[serde(default = "default_project")]
    project: String,
    /// Allow non-Git roots.
    #[serde(default)]
    force_no_git: bool,
    #[serde(
        default,
        deserialize_with = "deserialize_usize_lenient::deserialize_option"
    )]
    depth: Option<usize>,
    #[serde(default = "default_loc_threshold")]
    loc_threshold: usize,
    /// Relative path prefixes.
    #[serde(default, alias = "path")]
    paths: Vec<String>,
    #[serde(default, alias = "files")]
    files_only: bool,
    #[serde(default, alias = "match")]
    path_filter: Option<String>,
    /// Largest N files.
    #[serde(
        default,
        deserialize_with = "deserialize_usize_lenient::deserialize_option"
    )]
    top: Option<usize>,
    /// Largest N summary.
    #[serde(
        default,
        deserialize_with = "deserialize_usize_lenient::deserialize_option"
    )]
    summary: Option<usize>,
    #[serde(default)]
    show_hidden: bool,
    #[serde(default)]
    show_ignored: bool,
    /// Only generated, vendor or build files.
    #[serde(default)]
    find_artifacts: bool,
}

/// Inputs for `focus`: the directory to read, whether external consumers are
/// included (with an explicit inverse alias), and the dependency depth.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
struct FocusParams {
    /// Project root.
    #[serde(default = "default_project")]
    project: String,
    /// Allow non-Git roots.
    #[serde(default)]
    force_no_git: bool,
    directory: String,
    /// Include importers.
    #[serde(default = "default_true")]
    consumers: bool,
    /// Overrides consumers.
    #[serde(default)]
    no_consumers: bool,
    #[serde(
        default,
        deserialize_with = "deserialize_usize_lenient::deserialize_option"
    )]
    depth: Option<usize>,
    /// Refresh snapshot.
    #[serde(default)]
    rescan: bool,
    /// Must be false.
    #[serde(default)]
    expand_macros: bool,
}

/// Scope `follow` runs when the caller does not pick one — every trail at once.
fn default_follow_scope() -> String {
    "all".to_string()
}

/// Parameters for the `suppressions` MCP tool.
///
/// Mirrors `loct suppressions [OPTIONS] [ROOT]`.
///
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
struct SuppressionsParams {
    /// Project root.
    #[serde(default = "default_project")]
    project: String,
    /// Allow non-Git roots.
    #[serde(default)]
    force_no_git: bool,
    /// Filter by silencer kind, e.g. allow, noqa, ts-ignore, unsafe.
    #[serde(default, alias = "kind", alias = "types")]
    kinds: Vec<String>,
    /// Include .semgrepignore paths.
    #[serde(default)]
    include_fixtures: bool,
}

/// Inputs for `follow`: which signal trail to pursue, the handler name the
/// `trace` scope requires, and the per-trail cap.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
struct FollowParams {
    /// Project root.
    #[serde(default = "default_project")]
    project: String,
    /// Allow non-Git roots.
    #[serde(default)]
    force_no_git: bool,
    /// dead, cycles, twins, hotspots, trace, commands, events, pipelines or all.
    #[serde(default = "default_follow_scope")]
    scope: String,
    /// Required for trace.
    #[serde(default)]
    handler: Option<String>,
    /// Trails per scope.
    #[serde(
        default,
        deserialize_with = "deserialize_usize_lenient::deserialize_option"
    )]
    limit: Option<usize>,
    /// Twins CSV: EXACT, SHAPE_SIMILAR, NAME_COLLISION, IDIOM, structural or naming.
    #[serde(default)]
    class: Option<String>,
    /// Twin groups to skip.
    #[serde(default, deserialize_with = "deserialize_usize_lenient::deserialize")]
    offset: usize,
}

/// LOC at which `tree` flags a file as large when the caller sets no threshold.
fn default_loc_threshold() -> usize {
    500
}

/// Count the leading characters two strings share — the prefix component of the
/// directory suggestion score.
fn common_prefix_len(a: &str, b: &str) -> usize {
    a.chars()
        .zip(b.chars())
        .take_while(|(left, right)| left == right)
        .count()
}

/// Rank the snapshot's directories against a `focus` query that matched nothing
/// and return the closest names, so a typo comes back with candidates instead
/// of a bare failure. Falls back to the first directories when nothing scores.
fn suggest_directories(snapshot: &Snapshot, query: &str, max: usize) -> Vec<String> {
    if max == 0 {
        return Vec::new();
    }

    let mut dirs = BTreeSet::new();
    for file in &snapshot.files {
        if let Some(parent) = Path::new(&file.path).parent() {
            let dir = parent.to_string_lossy().replace('\\', "/");
            if !dir.is_empty() && dir != "." {
                dirs.insert(dir);
            }
        }
    }

    if dirs.is_empty() {
        return Vec::new();
    }

    let normalized_query = query.trim().trim_matches('/');
    let query_lower = normalized_query.to_ascii_lowercase();
    let query_last = normalized_query
        .split('/')
        .rfind(|part| !part.is_empty())
        .unwrap_or(normalized_query);
    let query_last_lower = query_last.to_ascii_lowercase();
    let query_tokens: Vec<_> = query_lower
        .split(['/', '_', '-', '.'])
        .filter(|token| token.len() >= 2)
        .collect();

    let mut scored: Vec<(String, usize)> = dirs
        .iter()
        .map(|dir| {
            let dir_lower = dir.to_ascii_lowercase();
            let mut score = 0usize;

            if !query_last_lower.is_empty() && dir.contains(query_last) {
                score += 100;
            }
            if query_last_lower.len() > 2 && dir_lower.contains(&query_last_lower) {
                score += 50;
            }
            if !query_lower.is_empty() {
                score += common_prefix_len(&dir_lower, &query_lower) * 10;
            }
            for token in &query_tokens {
                if dir_lower.contains(token) {
                    score += 3;
                }
            }

            (dir.clone(), score)
        })
        .filter(|(_, score)| *score > 0)
        .collect();

    if scored.is_empty() {
        return dirs.into_iter().take(max).collect();
    }

    scored.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    scored.into_iter().take(max).map(|(dir, _)| dir).collect()
}

// ============================================================================
// Server State - Bounded project cache
// ============================================================================

/// Retention budget, independent of the number of projects. Weight is twice
/// the serialized payload size to allow for strings/collection overhead; this
/// bounds estimated cache retention, not process RSS or in-flight request Arcs.
const SNAPSHOT_CACHE_WEIGHT_BUDGET: usize = 512 * 1024 * 1024;

/// Count a payload without allocating a second serialized snapshot. Stop as
/// soon as it cannot fit, rather than walking the rest of an oversized graph.
struct SnapshotWeightCounter {
    bytes: usize,
    limit: usize,
}

impl io::Write for SnapshotWeightCounter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.len() > self.limit.saturating_sub(self.bytes) {
            return Err(io::Error::other("snapshot exceeds cache retention budget"));
        }
        self.bytes += buf.len();
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn snapshot_cache_weight(snapshot: &Snapshot, budget: usize) -> Option<usize> {
    let mut counter = SnapshotWeightCounter {
        bytes: 0,
        limit: budget / 2,
    };
    serde_json::to_writer(&mut counter, snapshot).ok()?;
    let weight = counter
        .bytes
        .saturating_mul(2)
        .max(std::mem::size_of::<Snapshot>());
    (weight <= budget).then_some(weight)
}

struct CachedSnapshot {
    environment: String,
    snapshot: Arc<Snapshot>,
    weight: usize,
}

/// A request owns its disk lease independently of the resident graph.
struct ServedSnapshot {
    environment: String,
    snapshot: Arc<Snapshot>,
    _lease: loctree::snapshot::store::LeaseHandle,
    warning: Option<&'static str>,
}

impl std::ops::Deref for ServedSnapshot {
    type Target = Snapshot;

    fn deref(&self) -> &Snapshot {
        &self.snapshot
    }
}

// Queued requests retain the same flight until each has obtained its answer.
type SnapshotFlight = Mutex<Option<Arc<ServedSnapshot>>>;

#[derive(Default)]
struct ProjectFlight {
    waiters: Weak<SnapshotFlight>,
    serving: Weak<ServedSnapshot>,
}

const ACTIVE_SNAPSHOT_LIMIT: usize = 2;
const SMALL_SNAPSHOT_FILE_LIMIT: usize = 2_000;

struct SnapshotRequest {
    deadline: Instant,
    warning: Cell<Option<&'static str>>,
}

tokio::task_local! {
    static SNAPSHOT_REQUEST: SnapshotRequest;
}

/// A bounded least-recently-used cache of project snapshots.
pub(crate) struct SnapshotCache {
    capacity: usize,
    weight_budget: usize,
    retained_weight: usize,
    entries: HashMap<PathBuf, CachedSnapshot>,
    recency: VecDeque<PathBuf>,
    flights: HashMap<PathBuf, ProjectFlight>,
    slots: Arc<Semaphore>,
}

impl SnapshotCache {
    /// Build an empty cache bounded to `capacity` projects.
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            capacity,
            weight_budget: SNAPSHOT_CACHE_WEIGHT_BUDGET,
            retained_weight: 0,
            entries: HashMap::new(),
            recency: VecDeque::new(),
            flights: HashMap::new(),
            slots: Arc::new(Semaphore::new(ACTIVE_SNAPSHOT_LIMIT)),
        }
    }

    fn flight(&mut self, project: &Path) -> Arc<SnapshotFlight> {
        self.flights.retain(|_, flight| {
            flight.waiters.strong_count() > 0 || flight.serving.strong_count() > 0
        });
        let entry = self.flights.entry(project.to_path_buf()).or_default();
        if let Some(flight) = entry.waiters.upgrade() {
            return flight;
        }
        // A request may still be rendering its result after the acquisition
        // group ended. Share that graph even when it did not enter the LRU.
        let flight = Arc::new(Mutex::new(entry.serving.upgrade()));
        entry.waiters = Arc::downgrade(&flight);
        flight
    }

    fn remember_served(&mut self, project: &Path, snapshot: &Arc<ServedSnapshot>) {
        self.flights
            .entry(project.to_path_buf())
            .or_default()
            .serving = Arc::downgrade(snapshot);
    }

    #[cfg(test)]
    fn with_budget(capacity: usize, weight_budget: usize) -> Self {
        Self {
            weight_budget,
            ..Self::new(capacity)
        }
    }

    /// Return a cached snapshot and mark it most-recently-used, so a hit protects
    /// the entry from the next eviction.
    #[cfg(test)]
    fn get(&mut self, project: &Path) -> Option<Arc<Snapshot>> {
        self.get_for_environment(project, None)
    }

    fn get_for_environment(
        &mut self,
        project: &Path,
        environment: Option<&str>,
    ) -> Option<Arc<Snapshot>> {
        let entry = self.entries.get(project)?;
        if environment.is_some_and(|environment| entry.environment != environment) {
            return None;
        }
        let snapshot = Arc::clone(&entry.snapshot);
        self.mark_recent(project);
        Some(snapshot)
    }

    /// Store a snapshot, evicting least-recently-used projects until both bounds
    /// hold. Return the first eviction for the caller's diagnostic. Oversized
    /// snapshots remain usable by the request, but are never retained here.
    #[cfg(test)]
    fn insert(&mut self, project: PathBuf, snapshot: Arc<Snapshot>) -> Option<PathBuf> {
        let weight = snapshot_cache_weight(&snapshot, self.weight_budget);
        self.insert_weighted(project, snapshot, weight, String::new())
    }

    fn insert_weighted(
        &mut self,
        project: PathBuf,
        snapshot: Arc<Snapshot>,
        weight: Option<usize>,
        environment: String,
    ) -> Option<PathBuf> {
        if let Some(previous) = self.entries.remove(&project) {
            self.retained_weight -= previous.weight;
            self.recency.retain(|entry| entry != &project);
        }
        if self.capacity == 0 || self.weight_budget == 0 {
            return None;
        }
        let Some(weight) = weight else {
            info!(
                "Snapshot for {:?} exceeds estimated cache retention budget; serving without retention",
                project
            );
            return None;
        };

        let mut first_evicted = None;
        while self.entries.len() >= self.capacity
            || self.retained_weight > self.weight_budget - weight
        {
            let evicted = self
                .recency
                .pop_front()
                .expect("non-empty cache must have a recency entry");
            let removed = self.entries.remove(&evicted).expect("recency entry exists");
            self.retained_weight -= removed.weight;
            first_evicted.get_or_insert(evicted);
        }
        self.retained_weight += weight;
        self.entries.insert(
            project.clone(),
            CachedSnapshot {
                environment,
                snapshot,
                weight,
            },
        );
        self.mark_recent(&project);
        first_evicted
    }

    /// Move a project to the newest end of the recency queue, removing any earlier
    /// entry so a project is never queued twice.
    fn mark_recent(&mut self, project: &Path) {
        if let Some(index) = self.recency.iter().position(|entry| entry == project) {
            self.recency.remove(index);
        }
        self.recency.push_back(project.to_path_buf());
    }
}

/// Universal server with a bounded multi-project snapshot cache.
#[derive(Clone)]
pub(crate) struct LoctreeServer {
    /// Cache of loaded snapshots per project.
    cache: Arc<RwLock<SnapshotCache>>,
    /// Tool router (generated by macro)
    tool_router: rmcp::handler::server::router::tool::ToolRouter<Self>,
}

impl LoctreeServer {
    /// Test-only constructor using the default cache capacity.
    #[cfg(test)]
    pub(crate) fn new() -> Self {
        Self::with_cache_capacity(args::DEFAULT_SNAPSHOT_CACHE_CAPACITY)
    }

    /// Build a server sharing an externally managed bounded snapshot cache.
    /// The HTTP transport passes one shared cache across all sessions so
    /// snapshots stay warm across separate MCP sessions/calls.
    pub(crate) fn with_shared_cache(cache: Arc<RwLock<SnapshotCache>>) -> Self {
        Self {
            cache,
            tool_router: Self::tool_router(),
        }
    }

    /// Build a server with its own bounded snapshot cache and tool router.
    /// Used by stdio transport and isolated tests.
    pub(crate) fn with_cache_capacity(snapshot_cache_capacity: usize) -> Self {
        Self::with_shared_cache(Arc::new(RwLock::new(SnapshotCache::new(
            snapshot_cache_capacity,
        ))))
    }

    /// Resolve project path to absolute, canonicalized path.
    ///
    /// Every MCP tool funnels its caller-supplied `project` string through this
    /// helper before any filesystem operation. The validation below sits in
    /// front of `PathBuf::from`/`canonicalize` precisely so the MCP server is
    /// safe on a shared server where the calling agent (Claude,
    /// Codex, Gemini, or a hosted client) is NOT trusted to stay inside the
    /// repo. See `validate_project_path` for the rule set and rejection model.
    ///
    /// If the path has no snapshot yet, `get_snapshot()` will auto-scan it.
    fn resolve_existing_project_path(project: &str) -> Result<PathBuf> {
        let allowed_roots = allowed_project_roots();
        let validated = validate_project_path(project, allowed_roots.as_deref())
            .with_context(|| format!("Invalid project path: {project}"))?;
        // Funnel through SanitizedPath::within_any for the post-canonical
        // boundary check so canonicalize + allowlist containment happen at
        // one auditable site visible to Semgrep's `tainted-path` dataflow.
        // When no allowlist is configured, fall back to the previous shape
        // (canonicalize + enforce_allowed_root no-op).
        let lexical_buf = validated.into_path_buf();
        match allowed_roots.as_deref() {
            Some(roots) => {
                let root_refs: Vec<&Path> = roots.iter().map(|p| p.as_path()).collect();
                let sanitized =
                    loctree::fs_utils::SanitizedPath::within_any(&root_refs, &lexical_buf)
                        .with_context(|| format!("Project directory not found: {project}"))?;
                Ok(sanitized.as_path().to_path_buf())
            }
            None => {
                let canon = lexical_buf
                    .canonicalize()
                    .with_context(|| format!("Project directory not found: {project}"))?;
                enforce_allowed_root(&canon, None)?;
                Ok(canon)
            }
        }
    }

    /// Canonicalize the caller's project and refuse it when it is not inside a git
    /// checkout, unless `force_no_git` opts a scratch directory in. This is the
    /// guard between an MCP call and an accidental scan of the whole filesystem.
    fn resolve_project(project: &str, force_no_git: bool) -> Result<PathBuf> {
        let canonical = Self::resolve_existing_project_path(project)?;
        if let Some(roots) = http_authorized_roots() {
            enforce_allowed_root(&canonical, Some(roots))?;
        }
        let git_root = find_git_root(&canonical);
        loctree::snapshot::validate_cache_base_for_root(&canonical)?;
        if !force_no_git && git_root.is_none() {
            anyhow::bail!(
                "Project is not inside a git repository: {}. Pass force_no_git=true to opt out for scratch directories.",
                canonical.display()
            );
        }
        Ok(canonical)
    }

    /// Get or load snapshot for a project. Auto-scans if needed and allowed.
    ///
    /// Scope guard: a snapshot whose `metadata.roots` does not match the
    /// requested `project` (after canonicalization) is treated as a
    /// foreign-scope artifact and forces a rescan. This protects the
    /// workspace-root flat-fallback from being polluted by sub-tree scans
    /// (e.g. fixture-only scans whose `snapshot_root` walks up to the
    /// workspace's git root and overwrites the project_id flat fallback).
    /// Mirrors the CLI guard in `cli/dispatch/mod.rs::load_or_create_snapshot_for_roots`.
    async fn get_snapshot(
        &self,
        project: &Path,
        load_options: SnapshotLoadOptions,
    ) -> Result<Arc<ServedSnapshot>> {
        let deadline = SNAPSHOT_REQUEST
            .try_with(|request| request.deadline)
            .unwrap_or_else(|_| loctree::snapshot::snapshot_wait_deadline());
        let project_owned = project.to_path_buf();
        let strategy = if load_options.force_no_git {
            loctree::snapshot::SnapshotRootStrategy::Exact
        } else {
            loctree::snapshot::SnapshotRootStrategy::Project
        };
        let snapshot_root = loctree::snapshot::resolve_snapshot_root_with_strategy(
            std::slice::from_ref(&project_owned),
            strategy,
        );
        let request = (!load_options.no_scan && !load_options.fail_stale)
            .then(|| loctree::snapshot::QueryScanRequest::observe(&snapshot_root));
        let flight = self.cache.write().await.flight(project);
        let mut active = tokio::time::timeout_at(deadline.into(), Arc::clone(&flight).lock_owned())
            .await
            .with_context(|| {
                let owner = loctree::snapshot::snapshot_lock_owner_pid(&snapshot_root).map_or_else(
                    || {
                        format!(
                            "server PID {} is acquiring this checkout",
                            std::process::id()
                        )
                    },
                    |pid| format!("checkout lock held by PID {pid}"),
                );
                format!(
                    "Timed out waiting for snapshot acquisition for {} ({owner})",
                    project.display()
                )
            })?;

        let runtime = tokio::runtime::Handle::current();
        let cache = Arc::clone(&self.cache);
        let served = tokio::task::spawn_blocking(move || {
            // Keep the flight alive even if the request times out while the
            // blocking worker is still running.
            let _flight = flight;
            let project = project_owned.as_path();
            let requested_roots =
                normalize_roots_for_scope_compare(std::iter::once(project), &snapshot_root);
            let scope_matches = |snap: &Snapshot| {
                normalize_roots_for_scope_compare(
                    snap.metadata.roots.iter().map(Path::new),
                    &snapshot_root,
                ) == requested_roots
            };
            let environment = loctree::snapshot::store::query_environment(project, load_options.force_no_git);
            let mut small = false;
            if let Some(served) = active.as_ref().filter(|served| {
                served.environment == environment && scope_matches(served)
            }) {
                small = served.files.len() < SMALL_SNAPSHOT_FILE_LIMIT;
                if request.as_ref().is_some_and(|request| request.accepts(served, &environment, load_options.fresh))
                    || (!load_options.fresh
                        && served.warning.is_none()
                        && !served.is_stale(&snapshot_root))
                {
                    return Ok(Arc::clone(served));
                }
            }

            // Queries already rendering retain their own graph and lease.
            *active = None;
            let (cached, slots, weight_budget) = {
                let mut cache = cache.blocking_write();
                let weight_budget = if cache.capacity == 0 { 0 } else { cache.weight_budget };
                (cache.get_for_environment(project, Some(&environment)), Arc::clone(&cache.slots), weight_budget)
            };
            if let Some(snapshot) = cached.filter(|cached| scope_matches(cached)) {
                small |= snapshot.files.len() < SMALL_SNAPSHOT_FILE_LIMIT;
                if !load_options.fresh {
                    let stale = snapshot.is_stale(&snapshot_root);
                    if stale && load_options.fail_stale {
                        anyhow::bail!(
                            "Snapshot is stale for {} and fail_stale=true (analysis generation {:?}, expected {:?}, compatible={}). Run 'loct scan' to refresh.",
                            project.display(),
                            snapshot.metadata.analysis_generation,
                            loctree::snapshot::ANALYSIS_GENERATION,
                            snapshot.analysis_is_compatible()
                        );
                    }
                    if !stale || load_options.no_scan {
                        let served = Arc::new(ServedSnapshot {
                            environment,
                            snapshot,
                            _lease: loctree::snapshot::lease_cached_snapshot(&snapshot_root)?,
                            warning: stale.then_some("Using a stale saved snapshot because no_scan=true."),
                        });
                        cache.blocking_write().remember_served(project, &served);
                        *active = Some(Arc::clone(&served));
                        return Ok(served);
                    }
                }
            }

            // Wait for this checkout's writer before occupying a server-wide
            // slot. The permit ends when hydration or scanning returns.
            info!("Loading snapshot for {:?}", project);
            let result = loctree::snapshot::acquire_snapshot_for_request(
                std::slice::from_ref(&project_owned),
                loctree::snapshot::SnapshotReusePolicy::Strict,
                &loctree::snapshot::AcquireOptions {
                    fresh: load_options.fresh,
                    no_scan: load_options.no_scan,
                    fail_stale: load_options.fail_stale,
                    quiet: false,
                    no_scan_uses_stale: true,
                    full_scan: load_options.fresh,
                    strategy,
                    force_non_git: load_options.force_no_git,
                    ..Default::default()
                },
                deadline,
                request.as_ref(),
                || {
                    if small {
                        return Ok(None);
                    }
                    runtime.block_on(async {
                        tokio::time::timeout_at(deadline.into(), Arc::clone(&slots).acquire_owned())
                            .await
                            .map_err(|_| {
                                io::Error::new(
                                    io::ErrorKind::TimedOut,
                                    format!(
                                        "Timed out waiting for a snapshot load or scan slot (held by PID {})",
                                        std::process::id()
                                    ),
                                )
                            })?
                            .map(Some)
                            .map_err(io::Error::other)
                    })
                },
            );
            let mut snapshot = result.map_err(|e| {
                if load_options.fail_stale {
                    anyhow::anyhow!(
                        "Snapshot unavailable for {} and fail_stale=true: {e}",
                        project.display()
                    )
                } else if load_options.no_scan {
                    anyhow::anyhow!(
                        "Snapshot unavailable for {} and no_scan=true: {e}",
                        project.display()
                    )
                } else {
                    anyhow::anyhow!("Failed to load snapshot for {}: {e}", project.display())
                }
            })?;
            let warning = snapshot.scan_warning().or_else(|| {
                (load_options.no_scan
                    && !load_options.fail_stale
                    && snapshot.is_stale(&snapshot_root))
                .then_some("Using a stale saved snapshot because no_scan=true.")
            });

            info!(
                "Snapshot loaded: {} files, {} edges",
                snapshot.files.len(),
                snapshot.edges.len()
            );

            let unstable = snapshot.scan_warning().is_some();
            // The transient graph has no persisted checkout lease. Keep
            // its warning attached for the authority receipts.
            let lease = snapshot.take_checkout_lease();
            let weight = if unstable || weight_budget == 0 {
                None
            } else {
                snapshot_cache_weight(&snapshot, weight_budget)
            };
            let served = Arc::new(ServedSnapshot {
                environment,
                snapshot: Arc::new(snapshot),
                _lease: lease,
                warning,
            });
            {
                let mut cache = cache.blocking_write();
                cache.remember_served(project, &served);
                if !unstable
                    && let Some(evicted) = cache.insert_weighted(
                        project.to_path_buf(), Arc::clone(&served.snapshot), weight, served.environment.clone(),
                    )
                {
                    info!(
                        "Evicted snapshot for {:?} from bounded in-memory cache",
                        evicted
                    );
                }
            }
            *active = Some(Arc::clone(&served));
            Ok(served)
        })
        .await
        .context("Snapshot acquisition worker failed")??;

        if let Some(warning) = served.warning {
            let _ = SNAPSHOT_REQUEST.try_with(|request| request.warning.set(Some(warning)));
        }
        Ok(served)
    }

    /// Validate file path: check if within project, return matched path from snapshot or error.
    fn resolve_file_in_snapshot(
        snapshot: &Snapshot,
        project: &Path,
        file: &str,
    ) -> Result<String, String> {
        let requested = assemble_lexical_path(file).map_err(|e| e.to_string())?;
        if requested.is_absolute() && !requested.starts_with(project) {
            return Err(format!(
                "File outside project: '{}' not in '{}'",
                file,
                project.display()
            ));
        }

        let normalized = if requested.is_absolute() {
            requested
                .strip_prefix(project)
                .unwrap_or(requested.as_path())
                .to_string_lossy()
                .replace('\\', "/")
        } else {
            requested.to_string_lossy().replace('\\', "/")
        };
        let normalized = normalized.trim_start_matches("./").to_string();

        if let Some(exact) = snapshot.files.iter().find(|f| {
            let path = f.path.trim_start_matches("./").replace('\\', "/");
            path == normalized
        }) {
            return Ok(exact.path.clone());
        }

        let suffix = format!("/{normalized}");
        let mut suffix_matches: Vec<_> = snapshot
            .files
            .iter()
            .filter(|f| {
                let path = f.path.trim_start_matches("./").replace('\\', "/");
                path.ends_with(&suffix)
            })
            .collect();
        suffix_matches.sort_by(|a, b| a.path.cmp(&b.path));

        if suffix_matches.len() == 1 {
            return Ok(suffix_matches[0].path.clone());
        }
        if suffix_matches.len() > 1 {
            return Err(format!(
                "Ambiguous file '{}': {}. Provide a repo-relative path.",
                file,
                suffix_matches
                    .iter()
                    .map(|f| f.path.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }

        Err(format!(
            "File '{}' not in snapshot. Run 'scan' or check path.",
            file
        ))
    }

    /// Whether the requested path resolves to a real file inside the project — the
    /// check that decides if a snapshot miss is worth a rescan.
    fn requested_file_exists(project: &Path, file: &str) -> bool {
        Self::resolve_existing_file_under_project(project, file).is_ok()
    }

    /// Resolve a caller-supplied file to an absolute path plus its repo-relative
    /// form, confined to the project. Rejects empty and NUL-bearing input, refuses
    /// anything that escapes the project, and requires the target to be a file.
    fn resolve_existing_file_under_project(
        project: &Path,
        file: &str,
    ) -> io::Result<(PathBuf, String)> {
        if file.trim().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "requested file path is empty",
            ));
        }
        if file.contains('\0') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "requested file path contains NUL byte",
            ));
        }
        let requested = assemble_lexical_path(file)?;
        let candidate = if requested.is_absolute() {
            requested
        } else {
            project.join(requested)
        };
        let sanitized = loctree::fs_utils::SanitizedPath::within(project, &candidate)?;
        let path = sanitized.as_path().to_path_buf();
        if !path.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "requested path is not a file",
            ));
        }
        let rel = path
            .strip_prefix(project)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        Ok((path, rel))
    }

    /// Classify a file's language from its extension, or from the whole filename
    /// for extensionless files such as `Makefile`.
    fn disk_file_language(path: &Path) -> String {
        let ext = path
            .extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| ext.to_ascii_lowercase())
            .unwrap_or_default();
        if !ext.is_empty() {
            return detect_language(&ext);
        }
        let filename = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        detect_language_from_filename(filename)
    }

    /// Build a core-only slice by reading the file straight off disk. This is the
    /// fallback for a file that genuinely exists but is excluded from the snapshot
    /// (for example by `.loctignore`), so an explicit request still gets an answer
    /// carrying the exclusion note.
    fn disk_core_slice_payload(
        project: &Path,
        file: &str,
        exclusion_note: &str,
    ) -> io::Result<serde_json::Value> {
        let (path, rel) = Self::resolve_existing_file_under_project(project, file)?;
        if loctree::fs_utils::is_private_source(&project.join(file))
            || loctree::fs_utils::is_private_source(&path)
            || loctree::fs_utils::GitIgnoreChecker::new(project)
                .is_some_and(|git| git.is_ignored(&path))
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("skipped private or ignored untracked file: {file}"),
            ));
        }
        let content = loctree::fs_utils::read_to_string_within(project, &path)?;
        let loc = content.lines().count();
        let language = Self::disk_file_language(&path);
        Ok(serde_json::json!({
            "target": file,
            "project": project.display().to_string(),
            "core_loc": loc,
            "dependencies": 0,
            "consumers": 0,
            "consumer_coverage": loctree::slicer::ConsumerCoverage::default(),
            "snapshot_exclusion": exclusion_note,
            "files": [{
                "path": rel,
                "layer": "core",
                "loc": loc,
                "language": language,
                "source": "disk_explicit_fallback"
            }]
        }))
    }

    /// Explain why a file that exists on disk is absent from the snapshot, naming
    /// the ignore rule that parked it.
    fn requested_file_ignore_explanation(project: &Path, file: &str) -> Option<String> {
        let (path, _) = Self::resolve_existing_file_under_project(project, file).ok()?;
        loctree::fs_utils::explain_ignore_for_path(project, &path)
    }

    /// Resolve a file against the snapshot, and on a miss for a file that does
    /// exist on disk, force one fresh scan and retry. Errors accumulate so the
    /// caller sees both the original miss and what the rescan found.
    async fn resolve_file_in_snapshot_or_refresh(
        &self,
        snapshot: Arc<ServedSnapshot>,
        project: &Path,
        file: &str,
        force_no_git: bool,
    ) -> Result<(Arc<ServedSnapshot>, String), String> {
        match Self::resolve_file_in_snapshot(&snapshot, project, file) {
            Ok(path) => Ok((snapshot, path)),
            Err(first_error) => {
                if snapshot.scan_warning().is_some() || !Self::requested_file_exists(project, file)
                {
                    return Err(first_error);
                }

                drop(snapshot);
                let refreshed = self
                    .get_snapshot(
                        project,
                        SnapshotLoadOptions {
                            fresh: true,
                            force_no_git,
                            ..Default::default()
                        },
                    )
                    .await
                    .map_err(|e| {
                        format!(
                            "{first_error}; requested file exists on disk, but fresh scan failed: {e:#}"
                        )
                    })?;

                let path = Self::resolve_file_in_snapshot(&refreshed, project, file).map_err(
                    |second_error| {
                        let exclusion = Self::requested_file_ignore_explanation(project, file)
                            .map(|note| format!("; detected exclusion: {note}"))
                            .unwrap_or_default();
                        format!(
                            "{first_error}; fresh scan completed but file is still absent: {second_error}{exclusion}"
                        )
                    },
                )?;

                Ok((refreshed, path))
            }
        }
    }

    /// Build the receipt block: which sections were loaded, the snapshot authority
    /// report, the bundle diagnostic, and a digest over session, project, and
    /// snapshot fingerprint. It is what lets a client prove which tree an answer
    /// came from.
    fn context_receipt_payload(
        session_id: &str,
        project: &Path,
        snapshot: &Snapshot,
        with_aicx: bool,
    ) -> serde_json::Value {
        use sha2::{Digest, Sha256};

        let mut loaded = vec![
            "identity",
            "risk",
            "action",
            "authority",
            "structural",
            "runtime",
        ];
        if with_aicx {
            loaded.push("memory");
        }

        let authority = snapshot.authority_report(project);
        let mut hasher = Sha256::new();
        hasher.update(session_id.as_bytes());
        hasher.update(project.display().to_string().as_bytes());
        hasher.update(authority.fingerprint.value.as_bytes());
        for section in &loaded {
            hasher.update(section.as_bytes());
        }
        let hash: String = hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();

        let bundle = bundle_diagnostic();
        let warnings: Vec<_> = snapshot.analysis_generation_warning().into_iter().collect();
        serde_json::json!({
            "sections_loaded": loaded,
            "warnings": warnings,
            "sections_skipped": if with_aicx { Vec::<&str>::new() } else { vec!["memory"] },
            "aicx": if with_aicx { "enabled" } else { "disabled" },
            "snapshot": authority,
            "bundle": bundle,
            "sha256": hash
        })
    }
}

// ============================================================================
// MCP Tool Implementations
// ============================================================================

#[tool_router]
impl LoctreeServer {
    /// Compose the full Agent Context Pack for a project, under a server-side deadline.
    #[tool(
        name = "context",
        annotations(read_only_hint = true),
        description = "Use instead of rg to map structure, runtime and risks before a task. Focus by file, task, scope or changed files."
    )]
    async fn context(&self, Parameters(params): Parameters<ContextParams>) -> String {
        let _in_flight = InFlightRequestGuard::enter();
        if let Some(refusal) = refuse_expand_macros(params.expand_macros) {
            return refusal;
        }
        // Server-side deadline keeps loctree-mcp ahead of the typical 120s MCP
        // client timeout so operators always receive a structured payload —
        // either the full response or a `deadline_exceeded` hint with a
        // fallback recipe (`no_scan=true`, narrower tools, or raising the env
        // override). Cooperative cancellation only fires at `.await` points,
        // so a long sync scan inside `get_snapshot` may still overshoot; the
        // operator-visible knob is still strictly better than a silent kill.
        let deadline = context_deadline();
        match tokio::time::timeout(deadline, self.context_inner(params)).await {
            Ok(response) => response,
            Err(_elapsed) => deadline_exceeded_response(deadline),
        }
    }

    /// The real `context` body, wrapped by the deadline. Resolves the project,
    /// loads a snapshot under the requested freshness policy, composes the pack,
    /// materializes the atlas, and returns either paginated markdown or the full
    /// JSON pack with its receipt.
    async fn context_inner(&self, params: ContextParams) -> String {
        let load_options = SnapshotLoadOptions::from_context(&params);
        let project = match Self::resolve_project(&params.project, params.force_no_git) {
            Ok(p) => p,
            Err(e) => return json_error(e),
        };

        let scope_mode = match params.scope_mode.as_deref() {
            Some(raw) => match loctree::ScopeMode::parse_cli(raw) {
                Ok(mode) => mode,
                Err(err) => return json_error(err),
            },
            None => loctree::ScopeMode::All,
        };

        let snapshot = match self.get_snapshot(&project, load_options).await {
            Ok(snapshot) => snapshot,
            Err(e) => return json_error(e),
        };

        let opts = ContextOptions {
            file: params.file.map(std::path::PathBuf::from),
            changed: params.changed,
            task: params.task,
            scopes: params.scope,
            scope_mode,
            with_aicx: params.with_aicx,
            no_aicx: params.no_aicx,
            project: Some(project.clone()),
            aicx_project_override: params.aicx_project,
            json: matches!(params.format, ContextFormat::Json),
            full: true,
            markdown: matches!(params.format, ContextFormat::Markdown),
            memory_hours: None,
            memory_limit: None,
            root_strategy: loctree::snapshot::SnapshotRootStrategy::Project,
            atlas_dir: None,
            clean_legacy_atlas: false,
        };

        let pack = tokio::task::spawn_blocking({
            let project = project.clone();
            let snapshot = Arc::clone(&snapshot);
            move || compose_context_pack_from_snapshot(&opts, &project, &snapshot)
        })
        .await;
        let pack = match pack {
            Ok(Ok(pack)) => pack,
            Ok(Err(err)) => return json_error(err),
            Err(err) => return json_error(err),
        };

        let session_id = format!(
            "ctx_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs()
        );
        let context_has_aicx = params.with_aicx && !params.no_aicx;

        let atlas = if snapshot.scan_warning().is_none() {
            materialize_context_atlas(&pack, &project, None).ok()
        } else {
            None
        };

        if matches!(params.format, ContextFormat::Markdown) {
            let full_markdown = render_context_markdown(&pack);
            let page = paginate_context_markdown(
                &full_markdown,
                params.section,
                context_markdown_budget(),
            );
            let status = if page.next_section.is_some() {
                "partial"
            } else {
                "complete"
            };

            // Full context is accounted for in the receipt: even when delivery is
            // paginated, the receipt carries the whole-pack digest, byte count,
            // and section total so a client can tick off complete delivery once
            // it has walked the cursor to the end.
            let mut receipt =
                Self::context_receipt_payload(&session_id, &project, &snapshot, context_has_aicx);
            if let Some(obj) = receipt.as_object_mut() {
                obj.insert(
                    "full_context".to_string(),
                    serde_json::json!({
                        "total_sections": page.total_sections,
                        "total_bytes": full_markdown.len(),
                        "sha256": full_markdown_sha256(&full_markdown),
                        "complete_in_this_response": page.next_section.is_none()
                            && page.section_start == 0,
                    }),
                );
            }

            let markdown_response = serde_json::json!({
                "protocol": "loctree.context_atlas.v1",
                "format": "markdown",
                "session": session_id,
                "status": status,
                "atlas": atlas.as_ref().map(|manifest| manifest.pointer_payload()),
                "pagination": {
                    "paginated": page.paginated,
                    "section": page.section_start,
                    "sections_emitted": page.sections_emitted,
                    "total_sections": page.total_sections,
                    "next_section": page.next_section,
                    "section_titles": page.section_titles,
                    "budget_chars": context_markdown_budget(),
                    "hint": page.next_section.map(|next| format!(
                        "Markdown paginated to stay under the MCP token cap. \
                        Call context(format=\"markdown\", section={next}) to continue, \
                        or open the materialized cards from the atlas pointer. \
                        Raise LOCT_MCP_CONTEXT_MAX_CHARS for larger single responses."
                    )),
                },
                "receipt": receipt,
                "markdown": page.markdown
            });

            return tool_json_response("context", Some(&project), markdown_response);
        }

        let core_response = serde_json::json!({
            "protocol": "loctree.context_atlas.v1",
            "session": session_id,
            "status": "complete",
            "atlas": atlas.as_ref().map(|manifest| manifest.pointer_payload()),
            "format": "json",
            "sections_loaded": if context_has_aicx {
                vec!["identity", "risk", "action", "authority", "structural", "runtime", "memory", "receipt"]
            } else {
                vec!["identity", "risk", "action", "authority", "structural", "runtime", "receipt"]
            },
            "sections_skipped": if context_has_aicx { Vec::<&str>::new() } else { vec!["memory"] },
            "receipt": Self::context_receipt_payload(
                &session_id,
                &project,
                &snapshot,
                context_has_aicx
            ),
            "advisory": "Use repo-view/focus/slice/find/impact/tree/follow for follow-up structural questions.",
            "data": {
                "schema_version": pack.schema_version,
                "project": pack.project,
                "risk": pack.risk,
                "action": pack.action,
                "authority": pack.authority,
                "structural": pack.structural,
                "runtime": pack.runtime,
                "memory": if context_has_aicx { Some(pack.memory) } else { None },
            }
        });

        tool_json_response("context", Some(&project), core_response)
    }

    /// Get repository overview for AI agents
    #[tool(
        name = "repo-view",
        annotations(read_only_hint = true),
        description = "Use instead of rg for a quick repository overview, languages, size, hubs and health."
    )]
    async fn repo_view(&self, Parameters(params): Parameters<ForAiParams>) -> String {
        let _in_flight = InFlightRequestGuard::enter();
        let project = match Self::resolve_project(&params.project, params.force_no_git) {
            Ok(p) => p,
            Err(e) => return format!("Error: {}", e),
        };

        let snapshot = match self
            .get_snapshot(
                &project,
                SnapshotLoadOptions {
                    force_no_git: params.force_no_git,
                    ..Default::default()
                },
            )
            .await
        {
            Ok(s) => s,
            Err(e) => return format!("Error loading project: {}", e),
        };

        let overview = build_repo_view(&snapshot, &project);
        let value = match serde_json::to_value(&overview) {
            Ok(v) => v,
            Err(e) => return format!("Serialization error: {e}"),
        };

        tool_json_response("repo-view", Some(&project), value)
    }

    fn slice_document(
        snapshot: &Snapshot,
        project: &Path,
        target_path: &str,
        config: &SliceConfig,
        rescan: bool,
    ) -> Option<serde_json::Value> {
        let slice = HolographicSlice::from_path(snapshot, target_path, config)?;
        let mut files = Vec::new();
        for core in &slice.core {
            files.push(serde_json::json!({
                "path": core.path,
                "layer": "core",
                "loc": core.loc,
                "language": core.language
            }));
        }
        for dep in &slice.deps {
            let import_type = snapshot
                .edges
                .iter()
                .find(|edge| edge.to == dep.path)
                .map(|edge| edge.label.as_str())
                .unwrap_or("unknown");
            files.push(serde_json::json!({
                "path": dep.path,
                "layer": "dependency",
                "loc": dep.loc,
                "language": dep.language,
                "depth": dep.depth,
                "import_type": import_type
            }));
        }
        for consumer in &slice.consumers {
            files.push(serde_json::json!({
                "path": consumer.path,
                "layer": "consumer",
                "loc": consumer.loc,
                "language": consumer.language,
                "depth": consumer.depth
            }));
        }
        Some(serde_json::json!({
            "target": slice.target,
            "project": project.display().to_string(),
            "depth": config.max_depth,
            "rescan": rescan,
            "consumers_included": config.include_consumers,
            "core_loc": slice.stats.core_loc,
            "dependencies": slice.stats.deps_files,
            "consumers": slice.stats.consumers_files,
            "consumer_coverage": slice.consumer_coverage,
            "files": files,
            "core_symbols": slice.core_symbols,
            "authority_labels": slice.authority_labels,
            "suggested_next": slice.suggested_next
        }))
    }

    /// Get file slice with dependencies and consumers
    #[tool(
        name = "slice",
        annotations(read_only_hint = true),
        description = "Use instead of rg to see imports and consumers around a file or batch of files."
    )]
    async fn slice(&self, Parameters(params): Parameters<SliceParams>) -> String {
        let _in_flight = InFlightRequestGuard::enter();
        if let Some(refusal) = refuse_expand_macros(params.expand_macros) {
            return refusal;
        }
        let file = params
            .file
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let files: Vec<String> = params
            .files
            .clone()
            .unwrap_or_default()
            .into_iter()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .collect();
        if file.is_none() && files.is_empty() {
            return "Error: slice requires file or files".to_string();
        }
        if file.is_some() && !files.is_empty() {
            return "Error: slice accepts file or files, not both".to_string();
        }
        let project = match Self::resolve_project(&params.project, params.force_no_git) {
            Ok(p) => p,
            Err(e) => return format!("Error: {}", e),
        };
        let config = SliceConfig {
            include_consumers: params.consumers && !params.no_consumers,
            max_depth: params.depth.unwrap_or(SliceConfig::default().max_depth),
            ..Default::default()
        };
        if !files.is_empty() {
            let snapshot = match self
                .get_snapshot(
                    &project,
                    SnapshotLoadOptions {
                        fresh: params.rescan,
                        force_no_git: params.force_no_git,
                        ..Default::default()
                    },
                )
                .await
            {
                Ok(snapshot) => snapshot,
                Err(error) => return format!("Error loading project: {error}"),
            };
            let mut slices = Vec::with_capacity(files.len());
            for file in &files {
                match Self::resolve_file_in_snapshot(&snapshot, &project, file) {
                    Ok(target) => match Self::slice_document(
                        &snapshot,
                        &project,
                        &target,
                        &config,
                        params.rescan,
                    ) {
                        Some(document) => slices.push(document),
                        None => slices.push(serde_json::json!({
                            "file": file,
                            "error": format!("Internal snapshot inconsistency for '{file}'")
                        })),
                    },
                    Err(error) => slices.push(serde_json::json!({
                        "file": file,
                        "error": error
                    })),
                }
            }
            return tool_json_response(
                "slice",
                Some(&project),
                serde_json::json!({
                    "batch": true,
                    "snapshot_pinned": true,
                    "count": slices.len(),
                    "slices": slices,
                    "project": project.display().to_string()
                }),
            );
        }
        let file = file.expect("single-file slice");

        let snapshot = match self
            .get_snapshot(
                &project,
                SnapshotLoadOptions {
                    fresh: params.rescan,
                    force_no_git: params.force_no_git,
                    ..Default::default()
                },
            )
            .await
        {
            Ok(s) => s,
            Err(e) => return format!("Error loading project: {}", e),
        };

        let (snapshot, target_path) = match self
            .resolve_file_in_snapshot_or_refresh(snapshot, &project, &file, params.force_no_git)
            .await
        {
            Ok(resolved) => resolved,
            Err(e) => match Self::disk_core_slice_payload(&project, &file, &e) {
                Ok(payload) => return tool_json_response("slice", Some(&project), payload),
                Err(_) => return format!("Error: {}", e),
            },
        };
        let Some(result) =
            Self::slice_document(&snapshot, &project, &target_path, &config, params.rescan)
        else {
            return format!(
                "Error: Internal snapshot inconsistency for '{}'. Run a fresh scan and retry.",
                file
            );
        };

        tool_json_response("slice", Some(&project), result)
    }

    /// Retrieve a symbol definition body from the shared library layer.
    #[tool(
        name = "body",
        annotations(read_only_hint = true),
        description = "Use instead of rg for a complete symbol body with its file and line range."
    )]
    async fn body(&self, Parameters(params): Parameters<BodyParams>) -> String {
        let _in_flight = InFlightRequestGuard::enter();
        if let Some(refusal) = refuse_expand_macros(params.expand_macros) {
            return refusal;
        }
        let project = match Self::resolve_project(&params.project, params.force_no_git) {
            Ok(project) => project,
            Err(err) => return json_error(err),
        };
        let snapshot = match self
            .get_snapshot(
                &project,
                SnapshotLoadOptions {
                    fresh: params.rescan,
                    force_no_git: params.force_no_git,
                    ..Default::default()
                },
            )
            .await
        {
            Ok(snapshot) => snapshot,
            Err(err) => return json_error(err),
        };

        let mut result = query_symbol_body(&snapshot, &params.symbol, params.line_cap)
            .filtered_to_file(params.file.as_deref());
        if let Err(error) =
            loctree::body::apply_read_limits(&mut result.bodies, params.max_chars, params.no_limit)
        {
            return serde_json::json!({ "error": error.message, "code": error.code, "details": error }).to_string();
        }
        // Body reads have explicit max_chars/no_limit choices. Do not apply
        // the generic tool budget or create a second full payload on disk.
        serde_json::to_string_pretty(&serde_json::json!({
            "project": project.display().to_string(),
            "file_filter": params.file,
            "total": result.bodies.len(),
            "result": result,
        }))
        .unwrap_or_else(json_error)
    }

    /// Find symbol definitions (supports multi-query: "foo|bar|baz")
    #[tool(
        name = "find",
        annotations(read_only_hint = true),
        description = "Use instead of rg for ranked symbols or source hits by name, mode, file, lang and limit. Previews show up to 20 hits, full=true gives details. Use offset to page and check skipped for coverage gaps. A cut list has truncated=true. For every literal or regex location use locations_only=true without paging. Literal matches identifier boundaries and supports A|B. Regex also matches substrings."
    )]
    async fn find(&self, Parameters(mut params): Parameters<FindParams>) -> String {
        use loctree::analyzer::cursor_surface::{FindPreset, cursor_surface_authority};
        let _in_flight = InFlightRequestGuard::enter();
        if let Some(refusal) = refuse_expand_macros(params.expand_macros) {
            return refusal;
        }
        let preset = match params
            .preset
            .as_deref()
            .map(str::parse::<FindPreset>)
            .transpose()
        {
            Ok(preset) => preset,
            Err(error) => return json_error(&error),
        };
        let mode = if params.mode.is_empty() {
            if preset.is_some() {
                "literal".into()
            } else {
                "symbols".into()
            }
        } else {
            params.mode.to_lowercase()
        };
        // `occurrences` is the CLI name for the same exact-literal scan
        // (`loct occurrences`); accept it as a mode alias so agents can use
        // either spelling. One scanner, one universe, no extra tool surface.
        let mode = if mode == "occurrences" {
            "literal".to_string()
        } else {
            mode
        };
        if !matches!(mode.as_str(), "symbols" | "discover" | "literal" | "regex")
            && (params.with_aicx || params.exclude_tests || preset.is_some())
        {
            return json_error(
                "with_aicx, exclude_tests and preset support symbols/discover, literal and regex modes",
            );
        }
        if params.locations_only
            && (!matches!(mode.as_str(), "literal" | "regex")
                || !params.preview()
                || params.limit.is_some()
                || params.offset != 0
                || params.group_by_file)
        {
            return json_error(
                "locations_only requires literal or regex without paging, full, grouping, preset, count_only or memory",
            );
        }
        if mode != "ast" {
            if let Some(query) = params.query.take().filter(|s| !s.trim().is_empty()) {
                if !params.name.trim().is_empty() && params.name != query {
                    return json_error("find received conflicting name and query");
                }
                params.name = query;
            }
            if let Some(preset) = preset {
                params.name = preset.expand(&params.name, mode == "regex");
            } else if params.name.trim().is_empty() {
                return json_error(
                    "find requires name or preset (or query with mode=\"ast\"). Valid parameters: name, preset, mode (symbols, discover, who-imports, where-symbol, tagmap, literal, occurrences, regex, ast), file, project, query.",
                );
            }
        }
        let project = match Self::resolve_project(&params.project, params.force_no_git) {
            Ok(p) => p,
            Err(e) => return format!("Error: {}", e),
        };

        let snapshot = match self
            .get_snapshot(
                &project,
                SnapshotLoadOptions {
                    force_no_git: params.force_no_git,
                    ..Default::default()
                },
            )
            .await
        {
            Ok(s) => s,
            Err(e) => return format!("Error loading project: {}", e),
        };

        // Text search can still use tracked files in a text-only checkout.
        if snapshot.files.is_empty() && !matches!(mode.as_str(), "literal" | "regex") {
            let mut universe = IndexedUniverse::from_analyses(&[], None);
            loctree::text_universe::symbol_coverage(&project, &Default::default())
                .apply_to(&mut universe, |path| in_find_scope(path, &params));
            if !universe.scan_complete {
                return compact_response(
                    "find",
                    &project,
                    &serde_json::json!({
                        "error": "0 indexed files", "complete": false, "exclusions": universe.exclusions,
                    }),
                );
            }
            return json_error(
                "0 indexed files. Check the project root and ignore rules, then run loct scan --fresh.",
            );
        }
        let surface = preset.map(|_| cursor_surface_authority(&snapshot));

        if mode == "ast" {
            let query = params
                .query
                .clone()
                .filter(|value| !value.trim().is_empty())
                .or_else(|| {
                    let name = params.name.trim();
                    if name.is_empty() {
                        None
                    } else {
                        Some(params.name.clone())
                    }
                });
            let Some(query) = query else {
                return json_error("find mode=ast requires query");
            };
            let files = params.files.clone().unwrap_or_default();
            let request = loctree::ast_query::AstQueryRequest {
                root: &project,
                query: &query,
                lang: params.lang.as_deref(),
                files: &files,
                limit: params.limit,
                live: None,
            };
            return match loctree::ast_query::execute_ast_query(&snapshot, &request) {
                Ok(report) => tool_json_response(
                    "find",
                    Some(&project),
                    serde_json::json!({
                        "mode": "ast",
                        "query": query,
                        "project": project.display().to_string(),
                        "lang": params.lang,
                        "result": report
                    }),
                ),
                Err(error) => tool_json_response(
                    "find",
                    Some(&project),
                    serde_json::json!({
                        "mode": "ast",
                        "query": query,
                        "project": project.display().to_string(),
                        "lang": params.lang,
                        "error": error
                    }),
                ),
            };
        }

        // Mode: who-imports - reverse dependency query
        if mode == "who-imports" {
            let result = query_who_imports(&snapshot, &params.name);
            return tool_json_response(
                "find",
                Some(&project),
                serde_json::json!({
                    "mode": "who-imports",
                    "query": params.name,
                    "project": project.display().to_string(),
                    "results": result.results.iter().map(|m| serde_json::json!({
                        "file": m.file,
                        "line": m.line,
                        "context": m.context.clone()
                    })).collect::<Vec<_>>(),
                    "total": result.results.len()
                }),
            );
        }

        // Mode: where-symbol - symbol definition/export lookup
        if mode == "where-symbol" {
            let has_pipe = params.name.contains('|');
            let has_signature_shape = !has_pipe && params.name.split_whitespace().count() > 1;

            let mut result = query_where_symbol(&snapshot, &params.name);
            if has_signature_shape && result.results.is_empty() {
                if let Some(anchor) = signature_symbol_anchor(&params.name) {
                    result = query_where_symbol(&snapshot, &anchor);
                }
            } else if !has_signature_shape && has_pipe {
                result = query_where_symbol(&snapshot, &params.name);
            }

            if let Some(file_filter) = params.file.as_deref() {
                result
                    .results
                    .retain(|m| path_filter_matches(&m.file, file_filter));
            }

            if has_signature_shape && let Some(anchor) = signature_symbol_anchor(&params.name) {
                let exact_symbol_matches: Vec<_> = result
                    .results
                    .iter()
                    .filter(|m| {
                        m.context
                            .as_deref()
                            .is_some_and(|ctx| context_has_identifier(ctx, &anchor))
                    })
                    .cloned()
                    .collect();
                if !exact_symbol_matches.is_empty() {
                    result.results = exact_symbol_matches;
                }
            }

            let total = result.results.len();
            let take_n = params.limit.unwrap_or(total);
            return tool_json_response(
                "find",
                Some(&project),
                serde_json::json!({
                    "mode": "where-symbol",
                    "query": params.name,
                    "project": project.display().to_string(),
                    "file_filter": params.file,
                    "results": result.results.iter().take(take_n).map(|m| serde_json::json!({
                        "file": m.file,
                        "line": m.line,
                        "context": m.context.clone()
                    })).collect::<Vec<_>>(),
                    "total": total
                }),
            );
        }

        if mode == "crowd" {
            return tool_json_response(
                "find",
                Some(&project),
                serde_json::json!({
                    "error": "'crowd' mode was removed in 0.17 (replaced by Semantic Subsystem Twins). Run `loct twins --subsystems` or `follow(scope='twins')` instead.",
                    "replacement": "loct twins --subsystems",
                    "supported_modes": ["symbols", "discover", "who-imports", "where-symbol", "tagmap", "literal", "regex", "ast"]
                }),
            );
        }

        // Mode: tagmap - unified keyword search (files + facts + dead)
        if mode == "tagmap" {
            let keyword = &params.name;
            let keyword_lower = keyword.to_ascii_lowercase();
            let keyword_normalized = tagmap_normalize(keyword);

            // 1) files matching keyword in path
            let matching_files: Vec<_> = snapshot
                .files
                .iter()
                .filter(|f| tagmap_matches(&f.path, &keyword_lower, &keyword_normalized))
                .take(params.limit.unwrap_or(snapshot.files.len()))
                .map(|f| {
                    serde_json::json!({
                        "path": f.path,
                        "loc": f.loc
                    })
                })
                .collect();

            // 2) Rank and deduplicate the complete shared fact universe first.
            let mut fact_matches = collect_tagmap_facts(&snapshot.files, keyword);
            let fact_count = fact_matches.len();
            let facts_omitted = params
                .limit
                .map(|limit| fact_count.saturating_sub(limit))
                .unwrap_or(0);
            if let Some(limit) = params.limit {
                fact_matches.truncate(limit);
            }

            // 3) dead exports related to keyword
            let config = DeadFilterConfig::default();
            let mut dead = find_dead_exports(&snapshot.files, true, None, config);
            loctree::suppressions::ReviewedView::for_root(Path::new(&project)).dead(&mut dead);
            let related_dead: Vec<_> = dead
                .iter()
                .filter(|d| {
                    tagmap_matches(&d.file, &keyword_lower, &keyword_normalized)
                        || tagmap_matches(&d.symbol, &keyword_lower, &keyword_normalized)
                })
                .take(params.limit.unwrap_or(dead.len()))
                .map(|d| {
                    serde_json::json!({
                        "file": d.file,
                        "symbol": d.symbol,
                        "confidence": d.confidence,
                        "reason": d.reason
                    })
                })
                .collect();

            return tool_json_response(
                "find",
                Some(&project),
                serde_json::json!({
                    "mode": "tagmap",
                    "query": keyword,
                    "project": project.display().to_string(),
                    "files": {
                        "count": matching_files.len(),
                        "matches": matching_files
                    },
                    "facts": {
                        "count": fact_count,
                        "omitted_by_limit": if facts_omitted > 0 { Some(facts_omitted) } else { None },
                        "matches": fact_matches
                    },
                    "dead": {
                        "count": related_dead.len(),
                        "matches": related_dead
                    }
                }),
            );
        }

        // Mode: regex - raw file text scan with the same coverage accounting as
        // `loct find --regex`; this is deliberately distinct from symbol-name regex.
        if mode == "regex" {
            let mut regex_matches = match scan_regex_occurrences(
                &snapshot,
                &project,
                &params.name,
                ScanOptions {
                    whole_token: false,
                    no_generated: params.no_generated,
                },
                &params,
            ) {
                Ok(matches) => matches,
                Err(err) => {
                    return tool_json_response(
                        "find",
                        Some(&project),
                        serde_json::json!({
                            "error": format!("invalid regex: {err}"),
                            "mode": "regex",
                            "query": params.name,
                        }),
                    );
                }
            };
            if regex_matches.universe.indexed_files == 0
                && regex_matches.total == 0
                && regex_matches.universe.scan_complete
                && regex_matches.universe.text_coverage_notes().is_empty()
            {
                if params.locations_only {
                    return "0 hits on 0 lines in 0 files; incomplete; 0 indexed files. Check the project root and ignore rules.".into();
                }
                return json_error(
                    "0 indexed files. Search coverage is incomplete. Check the project root and ignore rules, then run loct scan --fresh.",
                );
            }
            if params.exclude_tests {
                regex_matches.exclude_test_hits(&snapshot);
            }
            retain_occurrence_lang(&mut regex_matches, params.lang.as_deref());
            if params.preview() {
                return occurrence_preview(&project, &mut regex_matches, &params);
            }
            let symbols = if params.with_aicx {
                loctree::analyzer::search::occurrence_memory_symbols(&snapshot, &regex_matches)
            } else {
                Vec::new()
            };
            let memory = find_memory(snapshot.clone(), &params, preset, symbols).await;
            apply_find_report(&mut regex_matches, &params);
            let total = regex_matches.total;
            let mut payload = serde_json::json!({
                "mode": "regex",
                "query": params.name,
                "project": project.display().to_string(),
                "file_filter": params.file,
                "matches": &regex_matches,
                "regex_trust": {
                    "matched_as_regex": true,
                    "absence_trustworthy": regex_matches.universe.searched_complete(),
                    "absence_trustworthy_for_scanned": regex_matches.universe.searched_complete(),
                    "absolute_absence_trustworthy": false,
                },
                "scope": regex_matches.scope,
                "total": total,
            });
            loctree::analyzer::search::attach_find_memory(&mut payload, memory.as_ref());
            if let Some(surface) = surface {
                payload["surface_authority"] = surface;
            }
            return tool_json_response("find", Some(&project), payload);
        }

        // Mode: literal - exact identifier-boundary scan (literal truth layer).
        // Reuses the shared multi-literal scanner, so `matches` is
        // byte-for-byte identical to `loct occurrences` / `loct find --literal`
        // for the same snapshot (including agent pipe-OR `A|B`). Fuzzy
        // name-similarity hints ride along in a strictly separate
        // `fuzzy_suggestions` block (source: "fuzzy") and are NEVER promoted
        // into the literal matches — a suggestion is not evidence.
        if mode == "literal" {
            let mut literal_matches = scan_literal_occurrences(
                &snapshot,
                &project,
                &params.name,
                ScanOptions {
                    whole_token: params.whole_token,
                    no_generated: params.no_generated,
                },
                &params,
            );
            if literal_matches.universe.indexed_files == 0
                && literal_matches.total == 0
                && literal_matches.universe.scan_complete
                && literal_matches.universe.text_coverage_notes().is_empty()
            {
                if params.locations_only {
                    return "0 hits on 0 lines in 0 files; incomplete; 0 indexed files. Check the project root and ignore rules.".into();
                }
                return json_error(
                    "0 indexed files. Search coverage is incomplete. Check the project root and ignore rules, then run loct scan --fresh.",
                );
            }
            if params.exclude_tests {
                literal_matches.exclude_test_hits(&snapshot);
            }
            retain_occurrence_lang(&mut literal_matches, params.lang.as_deref());
            if params.preview() {
                return occurrence_preview(&project, &mut literal_matches, &params);
            }
            let symbols = if params.with_aicx {
                loctree::analyzer::search::occurrence_memory_symbols(&snapshot, &literal_matches)
            } else {
                Vec::new()
            };
            let memory = find_memory(snapshot.clone(), &params, preset, symbols).await;
            apply_find_report(&mut literal_matches, &params);
            let total = literal_matches.total;
            let multi_literal = matches!(
                literal_matches.match_mode,
                loctree::analyzer::occurrences::MatchMode::MultiLiteral
            ) || params.name.contains('|');
            let mut fuzzy_files =
                loctree::analyzer::occurrences::search_files(&snapshot.files, params.exclude_tests);
            if let Some(file_filter) = params.file.as_deref() {
                fuzzy_files
                    .to_mut()
                    .retain(|f| path_filter_matches(&f.path, file_filter));
            }
            let fuzzy_suggestions = if multi_literal {
                let patterns = loctree::analyzer::occurrences::expand_literal_patterns(
                    std::slice::from_ref(&params.name),
                );
                let mut all = Vec::new();
                for pattern in &patterns {
                    all.extend(literal_fuzzy_suggestions(pattern, &fuzzy_files));
                }
                all
            } else {
                literal_fuzzy_suggestions(params.name.trim(), &fuzzy_files)
            };
            let mut payload = serde_json::json!({
                "mode": "literal",
                "query": literal_matches.query,
                "project": project.display().to_string(),
                "file_filter": params.file,
                "matches": &literal_matches,
                "fuzzy_suggestions": fuzzy_suggestions,
                "literal_trust": {
                    "multi_literal": multi_literal,
                    "matched_as_exact_string": true,
                    "absence_trustworthy": literal_matches.universe.searched_complete(),
                    "absence_trustworthy_for_scanned": literal_matches.universe.searched_complete(),
                    "absolute_absence_trustworthy": false,
                },
                "scope": literal_matches.scope,
                "total": total
            });
            // Output budget: when paging (`limit`/`offset`) cut the occurrence
            // list short, say so in one explicit line instead of leaving the
            // reader to diff `total` against `emitted`. `count_only` omits the
            // list on purpose, so it is not a truncation.
            let remaining = total.saturating_sub(literal_matches.offset + literal_matches.emitted);
            if remaining > 0 && !params.count_only {
                payload["more"] = serde_json::json!(format!("+{remaining} more"));
            }
            loctree::analyzer::search::attach_find_memory(&mut payload, memory.as_ref());
            if let Some(surface) = surface {
                payload["surface_authority"] = surface;
            }
            return tool_json_response("find", Some(&project), payload);
        }

        if mode != "symbols" && mode != "discover" {
            return tool_json_response(
                "find",
                Some(&project),
                serde_json::json!({
                    "error": format!("Unsupported find mode: {}", params.mode),
                    "supported_modes": ["symbols", "discover", "who-imports", "where-symbol", "tagmap", "literal", "regex", "ast"]
                }),
            );
        }

        // Default mode: symbols (existing behavior)
        // Normalize query: split by whitespace and join with | for OR matching (like CLI)
        let query = if params.name.contains('|') {
            // Already has pipe - use as-is
            params.name.clone()
        } else {
            // Split by whitespace, filter short tokens, join with |
            let tokens: Vec<&str> = params
                .name
                .split_whitespace()
                .filter(|t| t.len() >= 2)
                .collect();
            if tokens.is_empty() {
                params.name.clone()
            } else {
                tokens.join("|")
            }
        };

        // Use the same search infrastructure as CLI
        let search_files =
            loctree::analyzer::occurrences::search_files(&snapshot.files, params.exclude_tests);
        let lang_files;
        let search_files = if let Some(lang) = params.lang.as_deref() {
            lang_files = search_files
                .iter()
                .filter(|file| path_lang_matches(&file.path, lang))
                .cloned()
                .collect::<Vec<_>>();
            &lang_files
        } else {
            search_files.as_ref()
        };
        let mut search_results = run_search(&query, search_files, None);
        let indexed = snapshot
            .files
            .iter()
            .map(|file| file.path.as_str())
            .collect();
        loctree::text_universe::symbol_coverage(&project, &indexed)
            .apply_to(&mut search_results.universe, |path| {
                in_find_scope(path, &params)
            });

        let symbols = if params.with_aicx {
            search_results.memory_symbols(&snapshot)
        } else {
            Vec::new()
        };
        let memory = find_memory(snapshot.clone(), &params, preset, symbols).await;

        // Filter symbol matches by optional file scope while keeping counts exact.
        let filtered_symbol_files: Vec<_> = search_results
            .symbol_matches
            .files
            .iter()
            .filter(|f| {
                params
                    .file
                    .as_deref()
                    .is_none_or(|filter| path_filter_matches(&f.file, filter))
            })
            .collect();

        let mut role_definitions = 0usize;
        let mut role_usages = 0usize;
        let mut role_imports = 0usize;
        let mut matched_files: BTreeSet<&str> = BTreeSet::new();
        for f in &filtered_symbol_files {
            matched_files.insert(f.file.as_str());
            for m in &f.matches {
                match m.kind {
                    SymbolMatchKind::Definition => role_definitions += 1,
                    SymbolMatchKind::Import => role_imports += 1,
                    SymbolMatchKind::Usage => role_usages += 1,
                }
            }
        }

        let total_symbol_matches: usize =
            filtered_symbol_files.iter().map(|f| f.matches.len()).sum();
        // Convert param matches to JSON format (honoring optional file scope)
        let filtered_param_matches: Vec<_> = search_results
            .param_matches
            .iter()
            .filter(|pm| {
                params
                    .file
                    .as_deref()
                    .is_none_or(|filter| path_filter_matches(&pm.file, filter))
            })
            .collect();
        for pm in &filtered_param_matches {
            matched_files.insert(pm.file.as_str());
        }
        let files_matched = matched_files.len();

        // Preserve the original order within each rank, even in detailed replies.
        let mut ranked: Vec<_> = filtered_symbol_files
            .iter()
            .flat_map(|f| f.matches.iter().map(move |m| (f.file.as_str(), m)))
            .collect();
        let symbol = loctree::analyzer::search::symbol_token_from_context;
        ranked.sort_by_key(|(_, m)| {
            (
                !m.is_definition,
                m.is_definition && symbol(&m.context) != Some(query.as_str()),
            )
        });

        if params.preview() {
            let parameters = filtered_param_matches
                .iter()
                .map(|pm| (pm.file.as_str(), pm.line, pm.param_name.as_str()));
            let symbols = ranked
                .iter()
                .map(|(file, m)| (*file, Some(m.line), m.context.as_str()));
            let offset = params
                .offset
                .min(total_symbol_matches + filtered_param_matches.len());
            let limit = params.limit.unwrap_or(PREVIEW_LIMIT).min(PREVIEW_LIMIT);
            let hits = symbols.chain(parameters);
            // Read only the requested page, one source file at a time.
            let mut sites = std::collections::BTreeMap::new();
            for (index, (file, line, _)) in hits.clone().enumerate().skip(offset).take(limit) {
                if let Some(line) = line {
                    sites
                        .entry(file)
                        .or_insert_with(Vec::new)
                        .push((index, line));
                }
            }
            let mut page = std::collections::BTreeMap::new();
            for (file, locations) in sites {
                let Ok(source) =
                    loctree::fs_utils::read_to_string_within(&project, &project.join(file))
                else {
                    continue;
                };
                let lines: Vec<_> = source.lines().collect();
                for (i, line) in locations {
                    let text = if i < role_definitions {
                        declaration_signature(&lines, line)
                    } else {
                        line.checked_sub(1)
                            .and_then(|n| lines.get(n))
                            .map(|s| s.to_string())
                    };
                    if let Some(text) = text {
                        page.insert(i, text);
                    }
                }
            }
            let mut summary = find_preview(
                hits.enumerate().map(|(i, (file, line, fallback))| {
                    (
                        file,
                        line,
                        page.get(&i).map_or(fallback, String::as_str),
                        None,
                    )
                }),
                &search_results.universe,
                params.group_by_file,
                limit,
                offset,
            );
            for row in summary
                .lines
                .iter_mut()
                .take(role_definitions.saturating_sub(offset))
            {
                if let Some(pos) = row.find(": ") {
                    row.insert_str(pos + 2, "[definition] ");
                }
            }
            // Never substitute a prefix match or a clipped body for the first site.
            if offset == 0
                && limit > 0
                && let Some(&(file, m)) = ranked.first()
                && m.is_definition
                && symbol(&m.context) == Some(query.as_str())
            {
                let bodies = query_symbol_body_in_file(
                    &project,
                    &snapshot,
                    &query,
                    Some(FIND_DEFINITION_LINE_CAP),
                    Some(file),
                );
                summary.exact_definition = bodies
                    .bodies
                    .into_iter()
                    .find(|b| {
                        b.file == file
                            && b.start_line == m.line
                            && !b.truncated
                            && b.source.len() <= 800
                    })
                    .map(|b| serde_json::json!({"file": file, "line": m.line, "source": b.source}));
            }
            return compact_response("find", &project, &summary);
        }

        let symbol_matches: Vec<_> = ranked
            .iter()
            .copied()
            .take(params.limit.unwrap_or(total_symbol_matches))
            .map(|(file, m)| {
                serde_json::json!({
                    "file": file,
                    "symbol": symbol(&m.context),
                    "kind": if m.is_definition { "definition" } else { "usage" },
                    "line": m.line,
                    "context": m.context
                })
            })
            .collect();

        let param_limit = params
            .limit
            .map(|limit| limit.saturating_sub(symbol_matches.len()))
            .unwrap_or(filtered_param_matches.len());
        let param_matches: Vec<_> = filtered_param_matches
            .iter()
            .take(param_limit)
            .map(|pm| {
                serde_json::json!({
                    "file": pm.file,
                    "function": pm.function,
                    "param": pm.param_name,
                    "type": pm.param_type,
                    "line": pm.line
                })
            })
            .collect();

        let (mut definitions, definitions_total) = extract_find_definitions(
            &project,
            &snapshot,
            &query,
            search_files,
            &filtered_symbol_files,
            params.file.as_deref(),
        );

        if let Some(limit) = params.limit {
            definitions.truncate(limit);
        }

        // Convert semantic matches to JSON format
        let semantic_matches: Vec<_> = search_results
            .semantic_matches
            .iter()
            .map(|sm| {
                serde_json::json!({
                    "symbol": sm.symbol,
                    "file": sm.file,
                    "score": sm.score
                })
            })
            .collect();

        // Convert cross-match files to JSON format (files with 2+ query terms)
        let cross_matches: Vec<_> = search_results
            .cross_matches
            .iter()
            .map(|cm| {
                let terms: Vec<_> = cm
                    .matched_terms
                    .iter()
                    .map(|t| {
                        let type_tag = match &t.match_type {
                            loctree::analyzer::search::MatchType::Export { kind } => {
                                format!("EXPORT:{}", kind)
                            }
                            loctree::analyzer::search::MatchType::Import { source } => {
                                format!("IMPORT:{}", source)
                            }
                            loctree::analyzer::search::MatchType::Parameter {
                                function, ..
                            } => {
                                format!("PARAM:{}", function)
                            }
                        };
                        serde_json::json!({
                            "term": t.term,
                            "line": t.line,
                            "type": type_tag,
                            "context": t.context
                        })
                    })
                    .collect();
                serde_json::json!({
                    "file": cm.file,
                    "matched_terms": terms
                })
            })
            .collect();

        // Convert suppression matches to JSON format
        let suppression_matches: Vec<_> = search_results
            .suppression_matches
            .iter()
            .map(|sm| {
                serde_json::json!({
                    "file": sm.file,
                    "line": sm.line,
                    "type": sm.suppression_type,
                    "lint": sm.lint_name,
                    "context": sm.context
                })
            })
            .collect();

        let result = serde_json::json!({
            "query": query,
            "project": project.display().to_string(),
            "definitions": definitions,
            "definitions_total": definitions_total,
            "roles": {
                "definitions": role_definitions,
                "usages": role_usages,
                "imports": role_imports,
            },
            "caller_count": role_usages,
            "files_matched": files_matched,
            "symbol_matches": {
                "count": symbol_matches.len(),
                "matches": symbol_matches
            },
            "param_matches": {
                "count": param_matches.len(),
                "matches": param_matches
            },
            "semantic_matches": {
                "count": semantic_matches.len(),
                "matches": semantic_matches
            },
            "cross_matches": {
                "count": cross_matches.len(),
                "matches": cross_matches
            },
            "suppression_matches": {
                "count": suppression_matches.len(),
                "matches": suppression_matches
            },
            "dead_status": {
                "is_exported": search_results.dead_status.is_exported,
                "is_dead": search_results.dead_status.is_dead
            }
        });

        let no_primary_matches = definitions.is_empty()
            && symbol_matches.is_empty()
            && param_matches.is_empty()
            && semantic_matches.is_empty();
        let mut result = result;
        if let Some(private) = search_results
            .universe
            .exclusions
            .iter()
            .find(|e| e.kind == "private")
        {
            result["excluded_private_files"] =
                serde_json::json!({"count": private.files, "paths": private.sample});
        }
        loctree::analyzer::search::attach_find_memory(&mut result, memory.as_ref());
        if let Some(surface) = surface {
            result["surface_authority"] = surface;
        }
        if no_primary_matches && let Some(obj) = result.as_object_mut() {
            obj.insert(
                "suggestions".to_string(),
                serde_json::json!([
                    "Try a broader pattern or check spelling.",
                    "Browse available exports with repo-view()."
                ]),
            );
        }

        tool_json_response("find", Some(&project), result)
    }

    /// Analyze impact of changing/removing a file
    #[tool(
        name = "impact",
        annotations(read_only_hint = true),
        description = "Use instead of rg before changing a file to see direct and transitive consumers. Set compact=true for lists without chains."
    )]
    async fn impact(&self, Parameters(params): Parameters<ImpactParams>) -> String {
        let _in_flight = InFlightRequestGuard::enter();
        let bundle = bundle_diagnostic();
        if bundle.status != BundleCompatibility::Compatible {
            return tool_json_response(
                "impact",
                None,
                serde_json::json!({
                    "risk_level": "unknown",
                    "safe_to_delete": false,
                    "bundle": bundle,
                    "error": "bundle identity refused destructive authority"
                }),
            );
        }
        let project = match Self::resolve_project(&params.project, params.force_no_git) {
            Ok(p) => p,
            Err(e) => return format!("Error: {}", e),
        };

        let snapshot = match self
            .get_snapshot(
                &project,
                SnapshotLoadOptions {
                    force_no_git: params.force_no_git,
                    ..Default::default()
                },
            )
            .await
        {
            Ok(s) => s,
            Err(e) => return format!("Error loading project: {}", e),
        };

        // Validate file exists in snapshot
        let (snapshot, target_path) = match self
            .resolve_file_in_snapshot_or_refresh(
                snapshot,
                &project,
                &params.file,
                params.force_no_git,
            )
            .await
        {
            Ok(resolved) => resolved,
            Err(e) => match Self::disk_core_slice_payload(&project, &params.file, &e) {
                Ok(fallback_read) => {
                    let payload = serde_json::json!({
                        "file": params.file,
                        "project": project.display().to_string(),
                        "depth": params.depth,
                        "risk_level": "unknown",
                        "direct_consumers": {
                            "count": 0,
                            "files": []
                        },
                        "transitive_consumers": {
                            "count": 0,
                            "files": []
                        },
                        "safe_to_delete": false,
                        "snapshot_exclusion": fallback_read["snapshot_exclusion"].clone(),
                        "fallback_read": fallback_read
                    });
                    return tool_json_response("impact", Some(&project), payload);
                }
                Err(_) => return format!("Error: {}", e),
            },
        };

        let impact = analyze_impact(
            &snapshot,
            &target_path,
            &ImpactOptions {
                max_depth: params.depth,
                include_reexports: true,
            },
        );
        let direct = &impact.direct_consumers;
        let transitive = &impact.transitive_consumers;

        // Zero consumers in the import graph is absence of evidence, not
        // evidence of absence: manifests, build scripts, workflows, tests and
        // framework dispatch are not in the graph yet, so risk stays unknown.
        let risk = if direct.is_empty() {
            "unknown"
        } else if direct.len() > 10 || !transitive.is_empty() {
            "high"
        } else if direct.len() > 3 {
            "medium"
        } else {
            "low"
        };

        let removal_assessment = if direct.is_empty() && transitive.is_empty() {
            serde_json::json!({
                "status": "coverage_incomplete",
                "message": loctree::impact::COVERAGE_INCOMPLETE_DIAGNOSTIC,
                "unaccounted_surfaces": impact.coverage.gaps(),
            })
        } else {
            serde_json::json!({
                "status": "consumers_present",
                "message": "consumers found in the indexed import graph; removal would break them",
            })
        };

        let mut result = serde_json::json!({
            "file": params.file,
            "project": project.display().to_string(),
            "depth": params.depth,
            "max_depth_reached": impact.max_depth,
            "risk_level": risk,
            "direct_consumers": {
                "count": direct.len(),
                "files": direct.iter().map(|entry| &entry.file).collect::<Vec<_>>(),
            },
            "transitive_consumers": {
                "count": transitive.len(),
                "files": transitive.iter().map(|entry| &entry.file).collect::<Vec<_>>(),
            },
            // Return unknown when the graph does not cover all consumers.
            "safe_to_delete": false,
            "removal_assessment": removal_assessment,
            // Walk accounting: `mod` declarers listed but not expanded,
            // unrestricted reach, per-depth counts.
            "propagation": impact.propagation
        });

        if !params.compact {
            result["direct_consumers"]["entries"] = serde_json::json!(direct);
            result["transitive_consumers"]["entries"] = serde_json::json!(transitive);
        }
        compact_response("impact", &project, &result)
    }

    /// Compare the live project snapshot with a snapshot materialized from a git ref.
    #[tool(
        name = "diff",
        annotations(read_only_hint = true),
        description = "Use instead of rg to compare exports, edges and consumers across Git refs or snapshots."
    )]
    async fn diff(&self, Parameters(params): Parameters<DiffParams>) -> String {
        let _in_flight = InFlightRequestGuard::enter();
        let project = match Self::resolve_project(&params.project, params.force_no_git) {
            Ok(project) => project,
            Err(err) => return json_error(err),
        };
        if params.force_no_git {
            return json_error("diff requires git history; force_no_git is not supported");
        }

        let base_project = project.clone();
        let since = params.since.clone();
        let target = params.to.clone();
        let deadline = SNAPSHOT_REQUEST
            .try_with(|request| request.deadline)
            .unwrap_or_else(|_| loctree::snapshot::snapshot_wait_deadline());
        let acquired = tokio::task::spawn_blocking(move || {
            loctree::snapshot::with_snapshot_wait_deadline(deadline, || {
                loctree::git_snapshot::resolve_pair(&base_project, &since, target.as_deref())
            })
        })
        .await;
        let (base, current) = match acquired {
            Ok(Ok(value)) => value,
            Ok(Err(err)) => return json_error(err),
            Err(err) => return json_error(format!("diff worker failed: {err}")),
        };
        if let Some(warning) = current.snapshot.scan_warning() {
            let _ = SNAPSHOT_REQUEST.try_with(|request| request.warning.set(Some(warning)));
        }
        let repo = match GitRepo::discover(&project) {
            Ok(repo) => repo,
            Err(err) => return json_error(err),
        };
        let changed_files = if let Some(from) = &base.commit {
            let changes = match &current.commit {
                Some(to) => repo.changed_files(&from.hash, &to.hash),
                None if params.to.is_none() => repo.changed_files_in_worktree(&from.hash),
                None => Ok(vec![]),
            };
            match changes {
                Ok(files) => files,
                Err(err) => return json_error(err),
            }
        } else {
            vec![]
        };
        let from_commit = base.commit.as_ref().map(|commit| commit.hash.clone());
        let mut diff = SnapshotDiff::compare_fenced(
            &base.snapshot,
            &current.snapshot,
            base.commit,
            current.commit,
            &changed_files,
            params.include_artifacts,
        );

        let current_authority = current.snapshot.authority_report(&project);
        if params.with_aicx {
            if params.to.is_some() && diff.to_commit.is_none() {
                return json_error("with_aicx requires a git-backed target or the working tree");
            }
            let memory_project = project.clone();
            let cli_project = params.aicx_project.clone();
            let include_artifacts = params.include_artifacts;
            let structural = diff.clone();
            match run_bounded_aicx(move || {
                let repo = GitRepo::discover(&memory_project).map_err(|error| serde_json::json!({"error_kind": "git_error", "message": error.to_string()}))?;
                diff.enrich_aicx_memory(
                    &repo, &base.snapshot, &current.snapshot, cli_project, include_artifacts,
                )?;
                Ok(diff)
            })
            .await
            {
                Ok(enriched) => diff = enriched,
                Err(warning) => {
                    diff = structural;
                    let mut payload = serde_json::json!({
                        "project": project.display().to_string(),
                        "since": params.since,
                        "from_commit": from_commit,
                        "current_snapshot": current_authority,
                        "diff": diff,
                    });
                    payload["aicx_warning"] = warning
                        .get("aicx_warning")
                        .cloned()
                        .unwrap_or(warning);
                    return tool_json_response("diff", Some(&project), payload);
                }
            }
        }

        tool_json_response(
            "diff",
            Some(&project),
            serde_json::json!({
                "project": project.display().to_string(),
                "since": params.since,
                "from_commit": from_commit,
                "current_snapshot": current_authority,
                "diff": diff,
            }),
        )
    }

    /// Get directory tree with LOC counts
    #[tool(
        name = "tree",
        annotations(read_only_hint = true),
        description = "Use instead of rg to list paths and line counts with path_filter (regex), files_only, paths and depth."
    )]
    async fn tree(&self, Parameters(params): Parameters<TreeParams>) -> String {
        let _in_flight = InFlightRequestGuard::enter();
        let project = match Self::resolve_project(&params.project, params.force_no_git) {
            Ok(p) => p,
            Err(e) => return format!("Error: {}", e),
        };

        let snapshot = match self
            .get_snapshot(
                &project,
                SnapshotLoadOptions {
                    force_no_git: params.force_no_git,
                    ..Default::default()
                },
            )
            .await
        {
            Ok(s) => s,
            Err(e) => return format!("Error loading project: {}", e),
        };

        let path_filter = match params.path_filter.as_deref().map(regex::Regex::new) {
            Some(Ok(regex)) => Some(regex),
            Some(Err(err)) => return json_error(format!("invalid path_filter regex: {err}")),
            None => None,
        };
        let is_hidden = |path: &str| path.split('/').any(|part| part.starts_with('.'));
        let is_artifact = |path: &str, generated: bool| {
            generated
                || path.split('/').any(|part| {
                    matches!(
                        part,
                        "target" | "node_modules" | ".venv" | "venv" | "dist" | "build"
                    )
                })
        };
        let path_selected = |path: &str| {
            (params.paths.is_empty()
                || params.paths.iter().any(|prefix| {
                    let prefix = prefix.trim_matches('/');
                    path == prefix || path.starts_with(&format!("{prefix}/"))
                }))
                && path_filter
                    .as_ref()
                    .is_none_or(|regex| regex.is_match(path))
                && (params.show_hidden || !is_hidden(path))
        };
        let files = snapshot
            .files
            .iter()
            .filter(|file| params.show_ignored || !file.ignored)
            .filter(|file| path_selected(&file.path))
            .filter(|file| !params.find_artifacts || is_artifact(&file.path, file.is_generated))
            .collect::<Vec<_>>();

        let mut dir_loc: HashMap<String, usize> = HashMap::new();
        let mut large_files = Vec::new();

        for file in &files {
            // Accumulate LOC per directory
            let parts: Vec<&str> = file.path.split('/').collect();
            let max_depth = params.depth.unwrap_or(parts.len()).min(parts.len());
            for i in 1..=max_depth {
                let dir = parts[..i].join("/");
                *dir_loc.entry(dir).or_default() += file.loc;
            }

            large_files.push(serde_json::json!({
                "path": file.path,
                "loc": file.loc,
                "language": file.language,
                "is_large": file.loc >= params.loc_threshold,
            }));
        }

        // Sort directories by LOC
        let mut sorted_dirs: Vec<_> = dir_loc.into_iter().collect();
        sorted_dirs.sort_by(|a, b| a.0.cmp(&b.0));

        // Sort large files
        large_files.sort_by(|a, b| {
            b.get("loc")
                .and_then(|v| v.as_u64())
                .unwrap_or(0)
                .cmp(&a.get("loc").and_then(|v| v.as_u64()).unwrap_or(0))
        });

        let ranked_limit = params.top.or(params.summary);
        let file_entries = files
            .iter()
            .map(|file| {
                serde_json::json!({
                    "path": file.path,
                    "loc": file.loc,
                    "language": file.language,
                    "ignored": file.ignored,
                    "generated": file.is_generated,
                })
            })
            .collect::<Vec<_>>();
        let result = serde_json::json!({
            "project": project.display().to_string(),
            "total_files": files.len(),
            "total_loc": files.iter().map(|f| f.loc).sum::<usize>(),
            "depth": params.depth,
            "filters": {
                "paths": params.paths,
                "path_filter": params.path_filter,
                "show_hidden": params.show_hidden,
                "show_ignored": params.show_ignored,
                "find_artifacts": params.find_artifacts,
            },
            "directories": if params.files_only || params.top.is_some() { Vec::new() } else { sorted_dirs.iter().map(|(dir, loc)| serde_json::json!({
                "path": dir,
                "loc": loc
            })).collect::<Vec<_>>() },
            "files": if params.files_only { file_entries } else { Vec::new() },
            "top_files": if let Some(limit) = ranked_limit {
                large_files.iter().take(limit).collect::<Vec<_>>()
            } else {
                large_files.iter().filter(|file| file["is_large"] == true).take(10).collect::<Vec<_>>()
            },
            "loc_threshold": params.loc_threshold
        });

        tool_json_response("tree", Some(&project), result)
    }

    /// Focus on a specific directory
    #[tool(
        name = "focus",
        annotations(read_only_hint = true),
        description = "Use instead of rg for a directory’s exports, dependencies and consumers."
    )]
    async fn focus(&self, Parameters(params): Parameters<FocusParams>) -> String {
        let _in_flight = InFlightRequestGuard::enter();
        if let Some(refusal) = refuse_expand_macros(params.expand_macros) {
            return refusal;
        }
        let project = match Self::resolve_project(&params.project, params.force_no_git) {
            Ok(p) => p,
            Err(e) => return format!("Error: {}", e),
        };

        let snapshot = match self
            .get_snapshot(
                &project,
                SnapshotLoadOptions {
                    fresh: params.rescan,
                    force_no_git: params.force_no_git,
                    ..Default::default()
                },
            )
            .await
        {
            Ok(s) => s,
            Err(e) => return format!("Error loading project: {}", e),
        };

        let config = FocusConfig {
            include_consumers: params.consumers && !params.no_consumers,
            max_depth: params.depth.unwrap_or(FocusConfig::default().max_depth),
            ..Default::default()
        };
        let focus = match HolographicFocus::from_path(&snapshot, &params.directory, &config) {
            Some(focus) => focus,
            None => {
                let suggestions = suggest_directories(&snapshot, &params.directory, 3);
                let ignore_hint =
                    loctree::fs_utils::loctignore_exclusion_hint(&project, &params.directory);
                let error = match &ignore_hint {
                    Some(hint) => hint.clone(),
                    None => "No files found in this directory. Check the path.".to_string(),
                };
                return tool_json_response(
                    "focus",
                    Some(&project),
                    serde_json::json!({
                        "directory": params.directory,
                        "project": project.display().to_string(),
                        "error": error,
                        "loctignore_excluded": ignore_hint.is_some(),
                        "suggestions": suggestions
                    }),
                );
            }
        };
        let total_exports: usize = snapshot
            .files
            .iter()
            .filter(|file| focus.core.iter().any(|core| core.path == file.path))
            .map(|file| file.exports.len())
            .sum();

        let result = serde_json::json!({
            "directory": focus.target,
            "project": project.display().to_string(),
            "depth": config.max_depth,
            "rescan": params.rescan,
            "consumers_included": config.include_consumers,
            "summary": {
                "files": focus.core.len(),
                "total_loc": focus.stats.core_loc,
                "total_exports": total_exports,
                "internal_edges": focus.stats.internal_edges,
                "external_dependency_edges": focus.deps.len(),
                "external_consumer_edges": focus.consumers.len(),
            },
            "files": focus.core.iter().map(|f| {
                let exports = snapshot
                    .files
                    .iter()
                    .find(|file| file.path == f.path)
                    .map(|file| file.exports.len())
                    .unwrap_or_default();
                serde_json::json!({
                "path": f.path,
                "loc": f.loc,
                "language": f.language,
                "exports": exports
                })
            }).collect::<Vec<_>>(),
            "external_dependencies": focus.deps.iter().map(|f| &f.path).collect::<Vec<_>>(),
            "external_consumers": focus.consumers.iter().map(|f| &f.path).collect::<Vec<_>>(),
            "module_consumers": focus.consumers.iter().map(|f| serde_json::json!({
                "path": f.path,
                "loc": f.loc,
                "language": f.language,
                "authority": "LoctreeDerived"
            })).collect::<Vec<_>>(),
            "core_symbols": focus.core_symbols,
            "authority_labels": focus.authority_labels,
            "suggested_next": focus.suggested_next
        });

        tool_json_response("focus", Some(&project), result)
    }

    /// Follow signals flagged by repo-view at field level
    #[tool(
        name = "follow",
        annotations(read_only_hint = true),
        description = "Use instead of rg to trace handlers or investigate dead exports, cycles, twins and hotspots."
    )]
    async fn follow(&self, Parameters(params): Parameters<FollowParams>) -> String {
        let _in_flight = InFlightRequestGuard::enter();
        let project = match Self::resolve_project(&params.project, params.force_no_git) {
            Ok(p) => p,
            Err(e) => return format!("Error: {}", e),
        };

        let snapshot = match self
            .get_snapshot(
                &project,
                SnapshotLoadOptions {
                    force_no_git: params.force_no_git,
                    ..Default::default()
                },
            )
            .await
        {
            Ok(s) => s,
            Err(e) => return format!("Error loading project: {}", e),
        };

        let scope = params.scope.to_lowercase();
        let limit = params.limit;
        let mut trails = serde_json::Map::new();

        // Dead exports trail
        if scope == "dead" || scope == "all" {
            let config = DeadFilterConfig::default();
            let mut dead = find_dead_exports(&snapshot.files, true, None, config);
            loctree::suppressions::ReviewedView::for_root(Path::new(&project)).dead(&mut dead);

            // Find nearest candidate consumers for each dead export
            let signals: Vec<_> = dead
                .iter()
                .take(limit.unwrap_or(dead.len()))
                .map(|d| {
                    // Find files that import from the same directory (potential wiring candidates)
                    let dir = Path::new(&d.file)
                        .parent()
                        .map(|p| p.to_string_lossy().to_string())
                        .unwrap_or_default();
                    let candidates: Vec<_> = snapshot
                        .edges
                        .iter()
                        .filter(|e| e.to.starts_with(&dir) && e.from != d.file)
                        .map(|e| e.from.clone())
                        .collect::<std::collections::HashSet<_>>()
                        .into_iter()
                        .collect();

                    let loc = snapshot
                        .files
                        .iter()
                        .find(|f| f.path == d.file)
                        .map(|f| f.loc)
                        .unwrap_or(0);

                    serde_json::json!({
                        "file": d.file,
                        "symbol": d.symbol,
                        "confidence": d.confidence,
                        "reason": d.reason,
                        "loc": loc,
                        "nearest_candidates": candidates,
                        "action": "remove or wire into candidate consumers"
                    })
                })
                .collect();

            trails.insert(
                "dead_exports".to_string(),
                serde_json::json!({
                    "total": dead.len(),
                    "shown": signals.len(),
                    "signals": signals
                }),
            );
        }

        // Cycles trail
        if scope == "cycles" || scope == "all" {
            let edges: Vec<_> = snapshot
                .edges
                .iter()
                .map(|e| (e.from.clone(), e.to.clone(), e.label.clone()))
                .collect();
            let mut cycles = find_cycles(&edges);
            let view = loctree::suppressions::ReviewedView::for_root(Path::new(&project));
            cycles.retain(|nodes| !view.cycle_suppressed(nodes));

            let signals: Vec<_> = cycles
                .iter()
                .take(limit.unwrap_or(cycles.len()))
                .map(|chain| {
                    // Calculate total LOC in cycle
                    let total_loc: usize = chain
                        .iter()
                        .filter_map(|f| snapshot.files.iter().find(|a| a.path == *f))
                        .map(|a| a.loc)
                        .sum();

                    let mut weakest: Option<(&String, &String, usize)> = None;
                    for i in 0..chain.len() {
                        let from = &chain[i];
                        let to = &chain[(i + 1) % chain.len()];
                        let symbols_crossed = snapshot
                            .edges
                            .iter()
                            .filter(|e| e.from == *from && e.to == *to)
                            .count();
                        if symbols_crossed == 0 {
                            continue;
                        }
                        match weakest {
                            None => weakest = Some((from, to, symbols_crossed)),
                            Some((_, _, current)) if symbols_crossed < current => {
                                weakest = Some((from, to, symbols_crossed));
                            }
                            _ => {}
                        }
                    }

                    let (weakest_link, action) = match weakest {
                        Some((from, to, sym)) => (
                            serde_json::json!({
                                "from": from,
                                "to": to,
                                "symbols_crossed": sym
                            }),
                            {
                                let cycle = ClassifiedCycle::new(chain.clone(), &edges);
                                format!("{}; {}", cycle.compilability.description(),
                                    cycle.suggestion.as_deref().unwrap_or("Review coupling before refactoring"))
                            },
                        ),
                        None => (
                            serde_json::json!(null),
                            "graph anomaly: all chain edges have symbols_crossed == 0; verify analyzer edges".to_string(),
                        ),
                    };

                    serde_json::json!({
                        "chain": chain,
                        "length": chain.len(),
                        "total_loc": total_loc,
                        "weakest_link": weakest_link,
                        "action": action
                    })
                })
                .collect();

            trails.insert(
                "cycles".to_string(),
                serde_json::json!({
                    "total": cycles.len(),
                    "shown": signals.len(),
                    "signals": signals
                }),
            );
        }

        // Twins trail. Class filter and offset match CLI `loct twins` /
        // `follow twins`: structural classes page before naming classes,
        // the class filter runs before the window, and exact twins then
        // route twins share one limit.
        if scope == "twins" || scope == "all" {
            let class_filter = match params.class.as_deref() {
                Some(spec) if !spec.trim().is_empty() => {
                    match loctree::analyzer::twins::parse_twin_class_filter(spec) {
                        Ok(classes) => classes,
                        Err(err) => {
                            return tool_json_response(
                                "follow",
                                Some(&project),
                                serde_json::json!({
                                    "scope": scope,
                                    "error": err,
                                }),
                            );
                        }
                    }
                }
                _ => Vec::new(),
            };
            let mut twins = loctree::suppressions::ReviewedView::for_root(Path::new(&project))
                .twins(
                    &snapshot.files,
                    false,
                    None,
                    &mut TwinSources::for_request(&snapshot, std::path::Path::new(&project)),
                );
            loctree::analyzer::twins::order_twins_for_page(&mut twins);
            loctree::analyzer::twins::retain_twin_classes(&mut twins, &class_filter);

            let mut route_twins = detect_route_twins(&snapshot.files);
            if !class_filter.is_empty() {
                route_twins.clear();
            }
            let exact_total = twins.len();
            let route_total = route_twins.len();
            let family_total = exact_total + route_total;
            let windows = loctree::analyzer::twins::page_family_windows(
                &[exact_total, route_total],
                params.offset,
                limit,
            );
            let signals: Vec<_> = twins
                .iter()
                .skip(windows[0].0)
                .take(windows[0].1)
                .map(|twin| {
                    let files: Vec<_> = twin.locations.iter().map(|l| &l.file_path).collect();
                    serde_json::json!({
                        "symbol": twin.name,
                        "class": twin.class,
                        "files": files,
                        "locations": twin.locations.iter().map(|l| serde_json::json!({
                            "file": l.file_path,
                            "line": l.line,
                            "kind": l.kind,
                            "importers": l.import_count
                        })).collect::<Vec<_>>(),
                        "signature_similarity": twin.signature_similarity,
                        "classification": twin.classification,
                        "action": twin_action(twin)
                    })
                })
                .collect();

            let route_signals: Vec<_> = route_twins
                .iter()
                .skip(windows[1].0)
                .take(windows[1].1)
                .map(|rt| {
                    serde_json::json!({
                        "class": "route",
                        "framework": rt.framework,
                        "method": rt.method,
                        "path": rt.path,
                        "severity": rt.severity,
                        "registrations": rt.locations.iter().map(|loc| serde_json::json!({
                            "file": loc.file,
                            "line": loc.line,
                            "handler": loc.handler,
                        })).collect::<Vec<_>>(),
                    })
                })
                .collect();
            let returned = signals.len() + route_signals.len();

            trails.insert(
                "twins".to_string(),
                serde_json::json!({
                    "total": exact_total,
                    "shown": signals.len(),
                    "offset": params.offset,
                    "has_more": loctree::analyzer::twins::page_has_more(family_total, params.offset, returned),
                    "signals": signals,
                    "route_twins": {
                        "total": route_total,
                        "shown": route_signals.len(),
                        "signals": route_signals,
                    }
                }),
            );
        }

        // Hotspots trail (files with most direct importer files)
        if scope == "hotspots" || scope == "all" {
            let hubs =
                top_hubs_by_importers_direct(&snapshot, limit.unwrap_or(snapshot.files.len()));

            let signals: Vec<_> = hubs
                .iter()
                .map(|metric| {
                    let importers = metric.importers_direct;

                    let risk = if importers > 30 {
                        "high — changes here ripple everywhere"
                    } else if importers > 10 {
                        "medium — significant blast radius"
                    } else {
                        "low"
                    };

                    serde_json::json!({
                        "file": metric.file,
                        "importers": importers,
                        "importers_direct": metric.importers_direct,
                        "import_edges": metric.import_edges,
                        "loc": metric.loc,
                        "risk": risk,
                        "action": if importers > 20 { "split or freeze interface" } else { "monitor" }
                    })
                })
                .collect();

            trails.insert(
                "hotspots".to_string(),
                serde_json::json!({
                    "total": hubs.len(),
                    "shown": signals.len(),
                    "signals": signals
                }),
            );
        }

        // Trace trail - trace a specific Tauri handler end-to-end
        if scope == "trace" {
            let handler_name = match params.handler.as_deref() {
                Some(name) => name,
                None => {
                    return tool_json_response(
                        "follow",
                        Some(&project),
                        serde_json::json!({
                            "error": "trace scope requires 'handler' parameter",
                            "example": "follow(scope='trace', handler='toggle_assistant')",
                            "hint": "Use commands scope first to see available handlers"
                        }),
                    );
                }
            };

            let handler_lower = handler_name.to_lowercase();
            let matching: Vec<_> = snapshot
                .command_bridges
                .iter()
                .filter(|b| b.name.to_lowercase().contains(&handler_lower))
                .take(limit.unwrap_or(snapshot.command_bridges.len()))
                .map(|b| {
                    serde_json::json!({
                        "name": b.name,
                        "has_handler": b.has_handler,
                        "is_called": b.is_called,
                        "backend": b.backend_handler.as_ref().map(|(f, l)| serde_json::json!({
                            "file": f,
                            "line": l
                        })),
                        "frontend_calls": b.frontend_calls.iter().map(|(f, l)| serde_json::json!({
                            "file": f,
                            "line": l
                        })).collect::<Vec<_>>(),
                        "status": if b.has_handler && b.is_called {
                            "healthy"
                        } else if !b.has_handler && b.is_called {
                            "missing_handler"
                        } else if b.has_handler && !b.is_called {
                            "unused_handler"
                        } else {
                            "orphan"
                        }
                    })
                })
                .collect();

            trails.insert(
                "trace".to_string(),
                serde_json::json!({
                    "handler": handler_name,
                    "total": matching.len(),
                    "signals": matching
                }),
            );
        }

        // Commands trail - Tauri FE<->BE handler coverage
        if scope == "commands" {
            let total = snapshot.command_bridges.len();
            let missing: Vec<_> = snapshot
                .command_bridges
                .iter()
                .filter(|b| !b.has_handler && b.is_called)
                .map(|b| {
                    serde_json::json!({
                        "name": b.name,
                        "frontend_calls": b.frontend_calls.iter().map(|(f, l)| serde_json::json!({
                            "file": f,
                            "line": l
                        })).collect::<Vec<_>>()
                    })
                })
                .collect();
            let unused: Vec<_> = snapshot
                .command_bridges
                .iter()
                .filter(|b| b.has_handler && !b.is_called)
                .map(|b| {
                    serde_json::json!({
                        "name": b.name,
                        "backend": b.backend_handler.as_ref().map(|(f, l)| serde_json::json!({
                            "file": f,
                            "line": l
                        }))
                    })
                })
                .collect();
            let matched = total.saturating_sub(missing.len() + unused.len());

            trails.insert(
                "commands".to_string(),
                serde_json::json!({
                    "total": total,
                    "matched": matched,
                    "missing_handlers": {
                        "count": missing.len(),
                        "signals": missing
                    },
                    "unused_handlers": {
                        "count": unused.len(),
                        "signals": unused
                    }
                }),
            );
        }

        // Events trail - event emit/listen flow
        if scope == "events" {
            let mut event_bridges = snapshot.event_bridges.clone();
            let excluded = loctree::analyzer::classify::filter_event_bridges(
                &mut event_bridges,
                &snapshot.files,
            );
            let ghosts: Vec<_> = event_bridges
                .iter()
                .filter(|e| e.listens.is_empty() || e.emits.is_empty())
                .take(limit.unwrap_or(event_bridges.len()))
                .map(|e| {
                    let status = if e.emits.is_empty() {
                        "listen_only"
                    } else if e.listens.is_empty() {
                        "emit_only"
                    } else {
                        "healthy"
                    };

                    serde_json::json!({
                        "name": e.name,
                        "status": status,
                        "emits": e.emits.iter().map(|(f, l, k)| serde_json::json!({
                            "file": f,
                            "line": l,
                            "kind": k
                        })).collect::<Vec<_>>(),
                        "listens": e.listens.iter().map(|(f, l)| serde_json::json!({
                            "file": f,
                            "line": l
                        })).collect::<Vec<_>>(),
                        "is_fe_sync": e.is_fe_sync,
                        "same_file_sync": e.same_file_sync
                    })
                })
                .collect();

            let total_events = event_bridges.len();
            let ghost_count = event_bridges
                .iter()
                .filter(|e| e.listens.is_empty() || e.emits.is_empty())
                .count();

            trails.insert(
                "events".to_string(),
                serde_json::json!({
                    "total": total_events,
                    "ghost_events": ghost_count,
                    "signals": ghosts,
                    "excluded": excluded,
                    "action": "REVIEW",
                    "evidence_scope": "indexed emit/listen references; verify runtime consumers"
                }),
            );
        }

        // Pipelines trail - event/command/payload risks summary
        if scope == "pipelines" {
            let scan_results = scan_results_from_snapshot(&snapshot);
            let summary = build_pipeline_summary(
                &scan_results.global_analyses,
                &None,
                &None,
                &scan_results.global_fe_commands,
                &scan_results.global_be_commands,
                &scan_results.global_fe_payloads,
                &scan_results.global_be_payloads,
            );
            trails.insert("pipelines".to_string(), summary);
        }

        let result = serde_json::json!({
            "project": project.display().to_string(),
            "scope": params.scope,
            "trails": trails
        });

        tool_json_response("follow", Some(&project), result)
    }

    /// Inventory source-side silencers across the project (literal-only).
    #[tool(
        name = "suppressions",
        annotations(read_only_hint = true),
        description = "Use instead of rg to inventory literal lint suppressions by kind. This does not classify suppressions by intent."
    )]
    async fn suppressions(&self, Parameters(params): Parameters<SuppressionsParams>) -> String {
        let _in_flight = InFlightRequestGuard::enter();
        let project = match Self::resolve_project(&params.project, params.force_no_git) {
            Ok(p) => p,
            Err(e) => return json_error(e),
        };

        // Parse filter tokens. Unknown tokens fail fast with the same shape
        // as the CLI handler so MCP callers learn the vocabulary the same way.
        let mut filter: HashSet<SilencerKind> = HashSet::new();
        for raw in &params.kinds {
            for token in raw.split(',') {
                let token = token.trim();
                if token.is_empty() {
                    continue;
                }
                match SilencerKind::from_filter(token) {
                    Some(k) => {
                        filter.insert(k);
                    }
                    None => {
                        return json_error(format!(
                            "unknown kind '{}'. Valid: allow, dead-code, nosemgrep, ts-ignore, ts-expect-error, ts-nocheck, eslint-disable, noqa, type-ignore, pylint-disable, mypy-ignore, shellcheck, unsafe, unsafe-env-var, ignore",
                            token
                        ));
                    }
                }
            }
        }

        // .semgrepignore filtering ON by default — same hygiene as CLI.
        let extra_globs = resolve_ignore_globs(&project, !params.include_fixtures);
        let inv = silencer_inventory(&project, &filter, &extra_globs);

        tool_json_response(
            "suppressions",
            Some(&project),
            serde_json::json!({
                "tier": "free",
                "detection": "literal-only",
                "project": project.display().to_string(),
                "filter": params.kinds,
                "include_fixtures": params.include_fixtures,
                "total": inv.total,
                "total_files": inv.total_files,
                "excluded_by_ignore": inv.excluded_by_ignore,
                "counts": inv.counts,
                "files_per_kind": inv.files_per_kind,
                "matches": inv.matches,
            }),
        )
    }

    /// Score conceptual smear across two or more framings of the same task.
    #[tool(
        name = "prism",
        annotations(read_only_hint = true),
        description = "Use instead of rg to compare which files different descriptions of the same task reach."
    )]
    async fn prism(&self, Parameters(params): Parameters<PrismParams>) -> String {
        let _in_flight = InFlightRequestGuard::enter();
        if params.task.len() < 2 {
            return json_error(
                "prism requires at least two task framings; pass task=[\"a\", \"b\"]",
            );
        }

        let project = match Self::resolve_project(&params.project, params.force_no_git) {
            Ok(p) => p,
            Err(e) => return json_error(e),
        };

        let opts = loctree::cli::command::PrismOptions {
            tasks: params.task.clone(),
            project: Some(project.clone()),
            aicx_project_override: params.aicx_project.clone(),
            with_aicx: params.with_aicx && !params.no_aicx,
            no_aicx: params.no_aicx,
            json: true,
            limit: params.limit.max(1),
        };

        let snapshot = match self
            .get_snapshot(
                &project,
                SnapshotLoadOptions {
                    force_no_git: params.force_no_git,
                    ..Default::default()
                },
            )
            .await
        {
            Ok(snapshot) => snapshot,
            Err(error) => return json_error(error),
        };
        let report = match tokio::task::spawn_blocking(move || {
            loctree::run_prism_from_snapshot(&opts, &snapshot)
        })
        .await
        {
            Ok(Ok(report)) => report,
            Ok(Err(err)) => return json_error(err),
            Err(err) => return json_error(err),
        };

        match serde_json::to_value(&report) {
            Ok(value) => tool_json_response("prism", Some(&project), value),
            Err(err) => json_error(err),
        }
    }
}

// ============================================================================
// Server Handler Implementation
// ============================================================================

const BUILD_VERSION: &str = env!("LOCTREE_MCP_BUILD_VERSION");
/// Short commit the binary was built from, or `unknown` outside a checkout.
const GIT_COMMIT: &str = env!("LOCTREE_MCP_GIT_COMMIT");
/// Whether the build tree carried uncommitted changes, which means the binary
/// corresponds to no commit at all.
const GIT_DIRTY: bool = env!("LOCTREE_MCP_GIT_DIRTY").as_bytes()[0] == b'1';
/// Richer human-facing commit stamp: `git describe --always --dirty --tags`.
const GIT_DESCRIBE: &str = env!("LOCTREE_MCP_GIT_DESCRIBE");
/// One-line tool roster placed directly under the build banner in the
/// `initialize` instructions, so an agent sees the available surface before
/// reading the catalogue.
const TOOL_SURFACE_DIGEST: &str =
    "TOOLS: context,repo-view,focus,slice,body,find,impact,diff,tree,follow,suppressions,prism";

/// The tool catalogue half of the `initialize` instructions. The build-identity
/// header and compact surface digest are prepended at runtime in
/// [`LoctreeServer::get_info`].
const INSTRUCTIONS_BODY: &str = "Loctree MCP provides one sharp agent surface: 12 tools, backed by the shared Loctree library layer.\n\n\
                 START:\n\
                 - context(project, format?) - Complete Agent Context Pack: structural + runtime semantics + risk + action + optional AICX memory + authority labels. Pretty JSON by default; use format='markdown' for operator-readable context.\n\n\
                 MAP TOOLS:\n\
                 - repo-view(project) - Overview: files, LOC, languages, health, top hubs.\n\
                 - focus(directory) - Understand a module. Files, internal edges, external deps.\n\
                 - slice(file) - Before modifying. File + dependencies + consumers in one call. Also accepts files=[...] for one pinned snapshot; file and files are mutually exclusive.\n\
                 - body(symbol) - Complete source body/range by default (opt-in line_cap/max_chars) with extent and truncation metadata.\n\
                 - find(name) - Before creating. Modes: symbols, who-imports, where-symbol, tagmap, literal, regex (raw text with coverage accounting), ast (query, without a dummy name).\n\
                 - impact(file) - Before deleting. Direct + transitive consumers (blast radius).\n\
                 - diff(since) - Compare the current live snapshot with a git ref such as HEAD~1.\n\
                 - tree(project) - Directory structure with LOC counts.\n\
                 - follow(scope) - Pursue signals: dead, cycles, twins, hotspots, trace, commands, events, pipelines.\n\n\
                 SILENCER SURFACE:\n\
                 - suppressions(project, kinds?) - Source-side silencer inventory: Rust #[allow(...)], Rust #[ignore], Rust unsafe { ... } (env-var boilerplate split out), Semgrep nosemgrep, TypeScript @ts-ignore, ESLint eslint-disable, Python # noqa, Python # type: ignore, Shell # shellcheck disable. Literal-only detection. No semantic classification.\n\n\
                 POLARIZATION GATE:\n\
                 - prism(task=[a, b, ...]) - Score conceptual smear across task framings. Emits loctree.prism.v1 JSON.\n\n\
                 Reports such as health/findings/audit/coverage stay in the `loct` CLI, not the MCP tool list.\n\
                 All tools accept 'project' parameter (default: current dir).\n\
                 First use auto-scans if no snapshot exists.";

/// Build-identity header prepended to the `initialize` instructions. Kept as a
/// standalone helper so the regression tests can assert its exact shape.
fn build_identity_banner() -> String {
    let identity = mcp_bundle_identity();
    let bundle = bundle_diagnostic();
    format!(
        "BUILD: {} (git {GIT_DESCRIBE}). BUNDLE_AUTHORITY: {}. {}\n\n",
        identity.version_line(),
        bundle.authority,
        bundle.message
    )
}

/// This binary's identity marker, assembled from the build-time stamp.
fn mcp_bundle_identity() -> BundleIdentity<'static> {
    BundleIdentity::new(
        "loctree-mcp",
        BUILD_VERSION,
        GIT_COMMIT,
        GIT_DIRTY,
        BUILD_VERSION,
    )
}

/// Compare this binary against the installed `loct` core bundle. `impact`
/// consults the verdict and refuses destructive authority when the two
/// disagree, because a mismatched pair cannot be trusted about deletion safety.
fn bundle_diagnostic() -> BundleDiagnostic<'static> {
    compare_bundles(&core_bundle_identity("loct"), &mcp_bundle_identity())
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for LoctreeServer {
    async fn call_tool(
        &self,
        request: rmcp::model::CallToolRequestParams,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<rmcp::model::CallToolResponse, rmcp::ErrorData> {
        use rmcp::handler::server::tool::ToolCallContext;
        use rmcp::model::{CallToolResponse, ContentBlock};

        let state = SnapshotRequest {
            deadline: loctree::snapshot::snapshot_wait_deadline(),
            warning: Cell::new(None),
        };
        SNAPSHOT_REQUEST
            .scope(state, async {
                let mut response = self
                    .tool_router
                    .call(ToolCallContext::new(self, request, context))
                    .await?;
                if let CallToolResponse::Complete(result) = &mut response
                    && let Some(warning) = SNAPSHOT_REQUEST.with(|request| request.warning.get())
                {
                    match result.content.first_mut() {
                        Some(ContentBlock::Text(text)) => {
                            match serde_json::from_str::<serde_json::Value>(&text.text) {
                                Ok(serde_json::Value::Object(mut object)) => {
                                    object.insert("snapshot_warning".to_owned(), warning.into());
                                    text.text = serde_json::Value::Object(object).to_string();
                                }
                                Ok(_) => result.content.push(ContentBlock::text(warning)),
                                Err(_) => {
                                    text.text.insert_str(0, &format!("Warning: {warning}\n\n"))
                                }
                            }
                        }
                        _ => result.content.push(ContentBlock::text(warning)),
                    }
                }
                Ok(response)
            })
            .await
    }

    fn get_info(&self) -> ServerConfig {
        touch_activity();
        let mut capabilities = rmcp::model::ServerCapabilities::default();
        // rmcp marks ToolsCapability non-exhaustive: build via Default and
        // mutate the pub fields, struct expressions are refused (E0639).
        let mut tools = rmcp::model::ToolsCapability::default();
        tools.list_changed = Some(true);
        capabilities.tools = Some(tools);

        ServerConfig::new(capabilities)
            .with_server_info(
                // `version` carries the git commit as semver build metadata
                // (`0.13.0+g<sha>`), so an agent reading `serverInfo.version`
                // can tell a stale binary from a fresh one.
                rmcp::model::Implementation::new("loctree", BUILD_VERSION)
                    .with_title("Loctree MCP Server")
                    .with_description("Structural code intelligence for AI agents")
                    .with_website_url("https://github.com/Loctree/Loctree"),
            )
            .with_instructions(format!(
                "{}{}\n\n{INSTRUCTIONS_BODY}",
                build_identity_banner(),
                TOOL_SURFACE_DIGEST
            ))
    }
}

// ============================================================================
// Activity Watchdog & Single-Instance Lock
// ============================================================================

#[derive(Default)]
struct ActivityTracker {
    start: OnceLock<Instant>,
    last_ms: AtomicU64,
}

static ACTIVITY: std::sync::LazyLock<ActivityTracker> =
    std::sync::LazyLock::new(ActivityTracker::default);
static IN_FLIGHT_REQUESTS: AtomicUsize = AtomicUsize::new(0);

/// RAII guard tracking active MCP/HTTP requests so the idle watchdog never
/// terminates the daemon mid-flight (for example during a slow cold scan).
pub(crate) struct InFlightRequestGuard;

impl InFlightRequestGuard {
    pub(crate) fn enter() -> Self {
        IN_FLIGHT_REQUESTS.fetch_add(1, Ordering::AcqRel);
        touch_activity();
        Self
    }
}

impl Drop for InFlightRequestGuard {
    fn drop(&mut self) {
        touch_activity();
        IN_FLIGHT_REQUESTS.fetch_sub(1, Ordering::AcqRel);
    }
}

impl ActivityTracker {
    fn now_ms(&self) -> u64 {
        self.start.get_or_init(Instant::now).elapsed().as_millis() as u64
    }

    fn touch(&self) {
        self.last_ms.store(self.now_ms(), Ordering::Relaxed);
    }

    fn elapsed(&self) -> Duration {
        let last = self.last_ms.load(Ordering::Relaxed);
        Duration::from_millis(self.now_ms().saturating_sub(last))
    }
}

pub(crate) fn touch_activity() {
    ACTIVITY.touch();
}

pub(crate) fn time_since_last_activity() -> Duration {
    ACTIVITY.elapsed()
}

pub(crate) fn idle_timeout_from_env() -> Option<Duration> {
    const DEFAULT_IDLE_MINUTES: f64 = 30.0;
    let minutes = match std::env::var("LOCT_MCP_IDLE_MIN") {
        Ok(val) => match val.trim().parse::<f64>() {
            Ok(m) => m,
            Err(e) => {
                warn!(
                    "invalid LOCT_MCP_IDLE_MIN '{}': {}, using default {} min",
                    val, e, DEFAULT_IDLE_MINUTES
                );
                DEFAULT_IDLE_MINUTES
            }
        },
        Err(_) => DEFAULT_IDLE_MINUTES,
    };
    if minutes <= 0.0 {
        None
    } else {
        Some(Duration::from_secs_f64(minutes * 60.0))
    }
}

async fn run_idle_watchdog(idle_duration: Duration) {
    let check_interval = Duration::from_millis(50).min(idle_duration / 2);
    loop {
        tokio::time::sleep(check_interval).await;
        if IN_FLIGHT_REQUESTS.load(Ordering::Acquire) > 0 {
            continue;
        }
        if time_since_last_activity() >= idle_duration {
            if IN_FLIGHT_REQUESTS.load(Ordering::Acquire) > 0 {
                continue;
            }
            info!(
                "loctree-mcp idle timeout of {:.2?} reached with no requests; shutting down",
                idle_duration
            );
            break;
        }
    }
}

// Install Unix handlers synchronously, before a transport can announce readiness.
// An async function installs them only when select! polls that branch; a parent
// reacting to the listener announcement could otherwise send SIGTERM first.
fn wait_for_shutdown_signal() -> Result<impl std::future::Future<Output = ()>> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate())
            .context("failed to install SIGTERM handler before server startup")?;
        let mut sigint = signal(SignalKind::interrupt())
            .context("failed to install SIGINT handler before server startup")?;
        Ok(async move {
            tokio::select! {
                _ = sigint.recv() => {},
                _ = sigterm.recv() => {},
            }
        })
    }
    #[cfg(not(unix))]
    {
        Ok(async {
            let _ = tokio::signal::ctrl_c().await;
        })
    }
}

fn lock_disabled() -> bool {
    std::env::var("LOCT_MCP_NO_LOCK")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

#[derive(Debug)]
pub(crate) struct SingleInstanceLock {
    file: std::fs::File,
    lock_path: PathBuf,
    pid_path: PathBuf,
    project_root: PathBuf,
}

impl SingleInstanceLock {
    pub(crate) fn acquire(project_root: &Path) -> Result<Self, anyhow::Error> {
        let canonical = project_root
            .canonicalize()
            .unwrap_or_else(|_| project_root.to_path_buf());
        let cache_dir = loctree::snapshot::project_cache_dir(&canonical);
        std::fs::create_dir_all(&cache_dir).with_context(|| {
            format!(
                "could not create project cache dir for lock at {}",
                cache_dir.display()
            )
        })?;

        let lock_path = cache_dir.join("mcp.lock");
        let pid_path = cache_dir.join("mcp.pid");

        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .with_context(|| format!("could not open mcp lock file at {}", lock_path.display()))?;

        if !file
            .try_lock_exclusive()
            .with_context(|| format!("could not lock mcp lock file at {}", lock_path.display()))?
        {
            // Lock is held by an active process!
            let pid_str = std::fs::read_to_string(&pid_path).ok().or_else(|| {
                use std::io::{Read, Seek, SeekFrom};
                let mut content = String::new();
                let _ = file.seek(SeekFrom::Start(0));
                let _ = file.read_to_string(&mut content);
                if content.trim().is_empty() {
                    None
                } else {
                    Some(content)
                }
            });

            let pid_display = pid_str
                .as_deref()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .unwrap_or("unknown");

            anyhow::bail!(
                "loctree-mcp is already running for project '{}' (pid {}); refusing to start a second instance. (hint: reuse the existing instance or terminate pid {})",
                canonical.display(),
                pid_display,
                pid_display
            );
        }

        // We acquired the flock!
        let my_pid = std::process::id();
        let pid_payload = format!("{}\n", my_pid);

        if let Err(e) = std::fs::write(&pid_path, &pid_payload) {
            warn!("failed to write pidfile at {}: {e}", pid_path.display());
        }

        use std::io::{Seek, SeekFrom, Write};
        let _ = file.set_len(0);
        let _ = file.seek(SeekFrom::Start(0));
        let _ = file.write_all(pid_payload.as_bytes());
        let _ = file.flush();

        Ok(Self {
            file,
            lock_path,
            pid_path,
            project_root: canonical,
        })
    }

    pub(crate) fn pid_path(&self) -> &Path {
        &self.pid_path
    }

    pub(crate) fn lock_path(&self) -> &Path {
        &self.lock_path
    }

    pub(crate) fn project_root(&self) -> &Path {
        &self.project_root
    }
}

impl Drop for SingleInstanceLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.pid_path);
        let _ = FileExt::unlock(&self.file);
    }
}

// ============================================================================
// Main Entry Point
// ============================================================================

/// Parse the command line and dispatch: print the identity marker for
/// `--version`, run a `token` subcommand, or bring up the chosen transport.
/// Logging is pinned to stderr because stdout belongs to JSON-RPC.
async fn run_server() -> Result<()> {
    let args = Args::parse();

    if args.version {
        println!("{}", mcp_bundle_identity().version_line());
        return Ok(());
    }

    // Pin the default project root before serving so the first tool call
    // already resolves empty `project` fields against it. No `--root` keeps
    // the universal per-request behavior untouched.
    if let Some(root) = args.root.as_deref() {
        set_default_project_root(root);
    }

    // Initialize logging - MUST write to stderr, stdout is for MCP JSON-RPC
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        // Prevent tracing from recursively writing fallback errors to stderr when stderr is closed.
        .log_internal_errors(false)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| args.log_level.parse().unwrap_or_default()),
        )
        .init();

    // Maintenance subcommands run instead of serving.
    if let Some(Command::Token { action }) = &args.command {
        return auth::cli::run(action, args.token_store.as_deref()).await;
    }

    if args.allow_expand_macros {
        tracing::warn!("--allow-expand-macros is ignored. Macro expansion is disabled in MCP.");
    }
    payloads::spawn_payload_gc();
    if args
        .relay_url
        .as_deref()
        .is_some_and(|url| !url.trim().is_empty())
    {
        tracing::warn!("cloud-relay feature is not linked; ignoring --relay-url");
    }
    if matches!(args.transport, TransportKind::Http) {
        install_http_confinement();
        http::install_origin_allowlist(args.origin_allowlist.clone());
    }

    info!(
        "Starting loctree-mcp v{} (git {}) (universal, snapshot cache capacity {})",
        BUILD_VERSION, GIT_DESCRIBE, args.snapshot_cache_capacity
    );
    let project_dir = default_project();
    if args.root.is_some() {
        info!("Default project root pinned to {}", project_dir);
    }

    let canonical_root = Path::new(&project_dir)
        .canonicalize()
        .unwrap_or_else(|_| PathBuf::from(&project_dir));

    // Only the reusable HTTP daemon owns a lifetime PID. A stdio stream
    // belongs to one client and cannot be shared with another client.
    let _lock_guard = if matches!(args.transport, TransportKind::Stdio) || lock_disabled() {
        None
    } else {
        Some(SingleInstanceLock::acquire(&canonical_root)?)
    };

    if let Some(ref guard) = _lock_guard {
        info!(
            "Acquired single-instance lock for project '{}' (lockfile: {}, pidfile: {})",
            guard.project_root().display(),
            guard.lock_path().display(),
            guard.pid_path().display()
        );
    }

    touch_activity();

    let idle_duration_opt = idle_timeout_from_env();
    if let Some(idle_dur) = idle_duration_opt {
        info!("Idle watchdog configured: {:.2?}", idle_dur);
    }

    let shutdown_signal = wait_for_shutdown_signal()?;
    let auth_settings = AuthSettings::from_args(&args);

    tokio::select! {
        res = async {
            match args.transport {
                TransportKind::Stdio if args.exit_on_stdin_eof => Err(anyhow::anyhow!(
                    "--exit-on-stdin-eof is only valid with --transport http"
                )),
                TransportKind::Stdio => serve_stdio(args.snapshot_cache_capacity).await,
                TransportKind::Http if args.exit_on_stdin_eof => {
                    serve_http_until_stdin_eof(&args.bind, args.snapshot_cache_capacity, &auth_settings)
                        .await
                }
                TransportKind::Http => {
                    http::serve_http(&args.bind, args.snapshot_cache_capacity, &auth_settings).await
                }
            }
        } => res,
        _ = async {
            if let Some(dur) = idle_duration_opt {
                run_idle_watchdog(dur).await;
            } else {
                std::future::pending::<()>().await;
            }
        } => {
            info!("loctree-mcp idle timeout reached; exiting cleanly");
            Ok(())
        }
        _ = shutdown_signal => {
            info!("loctree-mcp shutdown signal received; exiting cleanly");
            Ok(())
        }
    }
}

/// Serve HTTP until either the server fails or the supervising watcher closes
/// its private stdin pipe. EOF is a kernel-owned parent-death signal: it still
/// arrives when the watcher is killed before any Rust `Drop` implementation
/// can run.
async fn serve_http_until_stdin_eof(
    bind: &str,
    snapshot_cache_capacity: usize,
    auth_settings: &AuthSettings,
) -> Result<()> {
    use tokio::io::AsyncReadExt;

    let stdin_eof = async {
        let mut stdin = tokio::io::stdin();
        let mut byte = [0_u8; 1];
        loop {
            match stdin.read(&mut byte).await {
                Ok(0) => return Ok::<(), std::io::Error>(()),
                Ok(_) => continue,
                Err(error) => return Err(error),
            }
        }
    };

    tokio::select! {
        result = http::serve_http(bind, snapshot_cache_capacity, auth_settings) => result,
        result = stdin_eof => {
            result.map_err(anyhow::Error::from)?;
            info!("supervisor stdin closed; stopping HTTP companion");
            Ok(())
        }
    }
}

/// Stdio transport — the default, line-delimited JSON-RPC over stdin/stdout.
/// Behaves exactly as previous versions of loctree-mcp.
async fn serve_stdio(snapshot_cache_capacity: usize) -> Result<()> {
    let server = LoctreeServer::with_cache_capacity(snapshot_cache_capacity);
    info!("Server ready. Listening on stdio...");
    server
        .serve(rmcp::transport::stdio())
        .await?
        .waiting()
        .await?;
    Ok(())
}

/// Install the SIGPIPE and panic handling first, then run the server. A broken
/// pipe means the client disconnected and exits successfully; anything else
/// logs and exits non-zero.
#[tokio::main]
async fn main() -> ExitCode {
    // Ignore SIGPIPE - allows broken pipe to be handled as error instead of signal
    ignore_sigpipe();

    // Install panic hook for clean shutdown on broken pipe
    install_panic_hook();

    match run_server().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            // Check if this is a broken pipe error (client disconnected)
            let err_str = format!("{:?}", e);
            if err_str.contains("Broken pipe") || err_str.contains("os error 32") {
                safe_stderr_log("[loctree-mcp] Client disconnected, shutting down");
                ExitCode::SUCCESS
            } else {
                safe_stderr_log(&format!("[loctree-mcp] Error: {:#}", e));
                ExitCode::FAILURE
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn diff_params_accept_historical_target_and_keep_default_worktree() {
        let current: super::DiffParams =
            serde_json::from_value(serde_json::json!({"since":"HEAD~1"}))
                .expect("default diff parameters");
        assert!(current.to.is_none());
        let historical: super::DiffParams =
            serde_json::from_value(serde_json::json!({"since":"v1", "to":"v2"}))
                .expect("historical diff parameters");
        assert_eq!(historical.to.as_deref(), Some("v2"));
    }

    use std::fs;
    use std::path::Path;

    use serde_json::Value;
    use tempfile::TempDir;

    use super::*;
    use loctree::atlas::atlas_dir_for_project;

    fn cached_snapshot(root: &str) -> Arc<Snapshot> {
        Arc::new(Snapshot::new(vec![root.to_string()]))
    }

    #[test]
    fn activity_tracker_advances() {
        let tracker = ActivityTracker::default();
        tracker.touch();
        let elapsed1 = tracker.elapsed();
        std::thread::sleep(Duration::from_millis(15));
        let elapsed2 = tracker.elapsed();
        assert!(elapsed2 >= elapsed1);

        tracker.touch();
        let reset_elapsed = tracker.elapsed();
        assert!(reset_elapsed <= Duration::from_millis(10));
    }

    #[test]
    fn single_instance_lock_unit() {
        let temp = TempDir::new().expect("tempdir");
        let project = temp.path();

        let lock1 = SingleInstanceLock::acquire(project).expect("acquire lock1");
        assert!(lock1.pid_path().exists());
        let pid_str = fs::read_to_string(lock1.pid_path()).expect("read pidfile");
        assert_eq!(pid_str.trim(), std::process::id().to_string());

        // Second acquire on the same project must fail
        let lock2_err = SingleInstanceLock::acquire(project).unwrap_err();
        let err_msg = lock2_err.to_string();
        assert!(err_msg.contains("already running"), "{err_msg}");
        assert!(
            err_msg.contains(&std::process::id().to_string()),
            "{err_msg}"
        );

        // Distinct project can acquire lock concurrently
        let temp2 = TempDir::new().expect("tempdir2");
        let lock_other = SingleInstanceLock::acquire(temp2.path()).expect("acquire other");
        assert!(lock_other.pid_path().exists());

        // Drop lock1: pidfile must be cleaned up
        let pid_path1 = lock1.pid_path().to_path_buf();
        drop(lock1);
        assert!(!pid_path1.exists(), "pidfile must be removed on drop");

        // Now acquire on project succeeds
        let lock3 = SingleInstanceLock::acquire(project).expect("acquire lock3");
        assert!(lock3.pid_path().exists());
        drop(lock3);
        drop(lock_other);
    }

    #[test]
    fn snapshot_cache_evicts_the_least_recently_used_project() {
        let mut cache = SnapshotCache::new(2);
        let first = PathBuf::from("/projects/first");
        let second = PathBuf::from("/projects/second");
        let third = PathBuf::from("/projects/third");

        assert_eq!(cache.insert(first.clone(), cached_snapshot("first")), None);
        assert_eq!(
            cache.insert(second.clone(), cached_snapshot("second")),
            None
        );
        assert!(
            cache.get(&first).is_some(),
            "a cache hit must refresh recency"
        );

        assert_eq!(
            cache.insert(third.clone(), cached_snapshot("third")),
            Some(second.clone())
        );
        assert!(cache.entries.contains_key(&first));
        assert!(!cache.entries.contains_key(&second));
        assert!(cache.entries.contains_key(&third));
    }

    #[test]
    fn snapshot_cache_capacity_zero_disables_retention() {
        let mut cache = SnapshotCache::new(0);
        let project = PathBuf::from("/projects/uncached");

        assert_eq!(
            cache.insert(project.clone(), cached_snapshot("uncached")),
            None
        );
        assert!(cache.get(&project).is_none());
        assert!(cache.entries.is_empty());
        assert!(cache.recency.is_empty());
        assert_eq!(cache.retained_weight, 0);
    }

    #[test]
    fn snapshot_cache_weight_counts_without_a_payload_buffer() {
        let snapshot = cached_snapshot("weighted");
        let encoded_size = serde_json::to_vec(snapshot.as_ref())
            .expect("cache fixture")
            .len();
        assert_eq!(
            snapshot_cache_weight(&snapshot, usize::MAX),
            Some((encoded_size * 2).max(std::mem::size_of::<Snapshot>()))
        );
        assert_eq!(snapshot_cache_weight(&snapshot, encoded_size), None);

        let mut counter = SnapshotWeightCounter { bytes: 0, limit: 4 };
        io::Write::write_all(&mut counter, b"1234").expect("cache fixture");
        assert!(io::Write::write_all(&mut counter, b"5").is_err());
        assert_eq!(counter.bytes, 4, "overflow must stop counting immediately");
    }

    #[test]
    fn snapshot_cache_weight_evicts_multiple_lru_entries_and_releases_arcs() {
        let small = cached_snapshot("small");
        let small_weight = snapshot_cache_weight(&small, usize::MAX).expect("cache fixture");
        let weak_small = Arc::downgrade(&small);
        let mut large = small.as_ref().clone();
        large.metadata.roots.push("x".repeat(small_weight));
        let large = Arc::new(large);
        let large_weight = snapshot_cache_weight(&large, usize::MAX).expect("cache fixture");
        let budget = small_weight + large_weight - 1;
        let mut cache = SnapshotCache::with_budget(4, budget);
        let first = PathBuf::from("/first");
        let second = PathBuf::from("/second");
        let third = PathBuf::from("/third");
        cache.insert(first.clone(), Arc::clone(&small));
        cache.insert(second.clone(), Arc::clone(&small));
        drop(small);
        assert!(cache.get(&first).is_some());

        assert_eq!(cache.insert(third.clone(), large), Some(second.clone()));
        assert!(!cache.entries.contains_key(&first));
        assert!(!cache.entries.contains_key(&second));
        assert!(cache.entries.contains_key(&third));
        assert_eq!(cache.retained_weight, large_weight);
        assert_eq!(cache.recency, VecDeque::from([third]));
        assert!(
            weak_small.upgrade().is_none(),
            "eviction must release cache Arcs"
        );
    }

    #[test]
    fn snapshot_cache_replacement_reaccounts_weight_and_cannot_bypass_budget() {
        let snapshot = cached_snapshot("replacement");
        let weight = snapshot_cache_weight(&snapshot, usize::MAX).expect("cache fixture");
        let project = PathBuf::from("/project");
        let mut cache = SnapshotCache::with_budget(3, weight);
        cache.insert(project.clone(), Arc::clone(&snapshot));
        cache.insert(project.clone(), Arc::clone(&snapshot));
        assert_eq!(cache.retained_weight, weight);
        assert_eq!(cache.recency.len(), 1);

        let mut oversized = snapshot.as_ref().clone();
        oversized.metadata.roots.push("x".repeat(weight));
        let oversized = Arc::new(oversized);
        cache.insert(project.clone(), Arc::clone(&oversized));
        assert!(
            cache.get(&project).is_none(),
            "an old generation must not survive rejection"
        );
        assert!(cache.entries.is_empty());
        assert!(cache.recency.is_empty());
        assert_eq!(cache.retained_weight, 0);
        assert_eq!(
            Arc::strong_count(&oversized),
            1,
            "request still owns the snapshot"
        );

        let mut disabled = SnapshotCache::with_budget(3, 0);
        disabled.insert(project, snapshot);
        assert!(disabled.entries.is_empty());
        assert_eq!(disabled.retained_weight, 0);
    }

    #[test]
    fn build_version_extends_crate_version_with_commit_metadata() {
        // Always starts with the plain crate version; in a git checkout it is
        // extended with `+g<sha>` build metadata. Robust when git is absent
        // (packaged build) — then it degrades to exactly the crate version.
        assert!(
            BUILD_VERSION.starts_with(env!("CARGO_PKG_VERSION")),
            "build version {BUILD_VERSION:?} must begin with crate version {:?}",
            env!("CARGO_PKG_VERSION")
        );
        let extended = BUILD_VERSION == env!("CARGO_PKG_VERSION")
            || BUILD_VERSION.contains("+g")
            || BUILD_VERSION.contains("+");
        assert!(
            extended,
            "unexpected build version shape: {BUILD_VERSION:?}"
        );
    }

    #[test]
    fn get_info_version_carries_the_build_stamp() {
        let info = LoctreeServer::new().get_info();
        assert_eq!(
            info.server_info.version, BUILD_VERSION,
            "serverInfo.version must expose the git-stamped build version so an \
             agent can spot a stale binary from the initialize handshake"
        );
        assert_eq!(info.server_info.name, "loctree");
    }

    #[test]
    fn get_info_instructions_lead_with_build_identity_banner() {
        let info = LoctreeServer::new().get_info();
        let instructions = info
            .instructions
            .expect("initialize instructions must be present");
        assert!(
            instructions.starts_with("BUILD: loctree-mcp "),
            "instructions must open with the build-identity banner, got: {:?}",
            &instructions[..instructions.len().min(60)]
        );
        assert!(
            instructions.contains(BUILD_VERSION) && instructions.contains(GIT_DESCRIBE),
            "banner must name both the build version and the git describe stamp"
        );
        assert!(
            instructions.contains("BUNDLE_AUTHORITY:"),
            "banner must state whether bundle authority is available"
        );
        assert_eq!(
            instructions.lines().nth(2),
            Some(TOOL_SURFACE_DIGEST),
            "compact tool digest should sit immediately after the build banner"
        );
        // The original tool catalogue must survive the prepend.
        assert!(
            instructions.contains("MAP TOOLS:") && instructions.contains("prism(task="),
            "tool catalogue body must be preserved after the banner"
        );
    }

    #[test]
    fn mixed_marker_detection_refuses_destructive_authority() {
        let cli = BundleIdentity::new(
            "loct",
            "0.14.0+gaaaaaaaa",
            "aaaaaaaa",
            false,
            "0.14.0+gaaaaaaaa",
        );
        let mcp = BundleIdentity::new(
            "loctree-mcp",
            "0.14.0+gbbbbbbbb",
            "bbbbbbbb",
            false,
            "0.14.0+gbbbbbbbb",
        );
        let diagnostic = compare_bundles(&cli, &mcp);
        assert_eq!(diagnostic.status, BundleCompatibility::Mixed);
        assert_eq!(diagnostic.authority, "refused");
    }

    /// Parse explicit values without changing the process environment.
    #[test]
    fn context_deadline_env_matrix() {
        assert_eq!(
            context_deadline_from_value(None),
            std::time::Duration::from_secs(90),
            "default applies when env var is unset"
        );

        assert_eq!(
            context_deadline_from_value(Some("30")),
            std::time::Duration::from_secs(30),
            "valid override is honored"
        );

        assert_eq!(
            context_deadline_from_value(Some("0")),
            std::time::Duration::from_secs(90),
            "zero falls back to default"
        );

        assert_eq!(
            context_deadline_from_value(Some("not-a-number")),
            std::time::Duration::from_secs(90),
            "garbage falls back to default"
        );
    }

    #[test]
    fn deadline_exceeded_response_is_well_formed_json() {
        let body = deadline_exceeded_response(std::time::Duration::from_secs(45));
        let value: Value = serde_json::from_str(&body).expect("valid JSON");
        assert_eq!(value["status"], "error");
        assert_eq!(value["error"], "deadline_exceeded");
        assert_eq!(value["deadline_secs"], 45);
        assert_eq!(value["protocol"], "loctree.context_atlas.v1");
        assert!(
            value["hint"]
                .as_str()
                .expect("hint is string")
                .contains(CONTEXT_DEADLINE_ENV),
            "hint should reference the env var name"
        );
        assert!(
            value["session"]
                .as_str()
                .expect("session is string")
                .starts_with("ctx_"),
            "session id should follow ctx_ prefix"
        );
    }

    /// A fixture the tools can actually scan: the guard refuses roots outside a
    /// git checkout, and the MCP tools scan in-process with no command line to
    /// pass an override on. Tests that exercise the guard itself want the
    /// non-git shape instead — see `non_git_fixture_project`.
    fn fixture_project() -> TempDir {
        let temp = non_git_fixture_project();
        // The guard (`require_git_scan_root_with` / `find_git_root`) only asks
        // whether `.git` exists, so a bare directory satisfies it. Shelling out
        // to `git init` would be both slower (36 call sites) and a violation of
        // `mcp_server_does_not_shell_out_to_loctree_cli`, which greps this whole
        // file — tests included — for process bridges.
        fs::create_dir_all(temp.path().join(".git")).expect("create .git marker");
        temp
    }

    /// The same fixture without a git checkout, for the two tests that assert
    /// how the scan guard behaves on a non-git root.
    fn non_git_fixture_project() -> TempDir {
        let temp = tempfile::tempdir().expect("create temp project");
        fs::create_dir_all(temp.path().join("src")).expect("create src dir");
        fs::write(
            temp.path().join("Cargo.toml"),
            r#"[package]
name = "context-fixture"
version = "0.1.0"
edition = "2024"
"#,
        )
        .expect("write Cargo.toml");
        fs::write(
            temp.path().join("src/lib.rs"),
            r#"pub mod foo;

pub fn public_entry() {
    foo::helper();
}"#,
        )
        .expect("write lib.rs");
        fs::write(
            temp.path().join("src/foo.rs"),
            r#"pub fn helper() -> &'static str {
    "ok"
}"#,
        )
        .expect("write foo.rs");
        temp
    }

    #[tokio::test]
    async fn server_retains_only_the_configured_number_of_loaded_projects() {
        let first = fixture_project();
        let second = fixture_project();
        let server = LoctreeServer::with_cache_capacity(1);
        let options = SnapshotLoadOptions {
            force_no_git: true,
            ..Default::default()
        };

        server
            .get_snapshot(first.path(), options)
            .await
            .expect("load first fixture snapshot");
        server
            .get_snapshot(second.path(), options)
            .await
            .expect("load second fixture snapshot");

        let cache = server.cache.read().await;
        assert_eq!(cache.entries.len(), 1);
        assert!(!cache.entries.contains_key(first.path()));
        assert!(cache.entries.contains_key(second.path()));
    }

    fn params_for(project: &Path) -> ContextParams {
        ContextParams {
            project: project.display().to_string(),
            force_no_git: true,
            no_scan: false,
            fail_stale: false,
            fresh: false,
            file: None,
            task: None,
            scope: Vec::new(),
            scope_mode: None,
            changed: false,
            with_aicx: true,
            no_aicx: true,
            aicx_project: None,
            format: ContextFormat::Json,
            section: None,
            expand_macros: false,
        }
    }

    async fn context_output(project: &Path, mutate: impl FnOnce(&mut ContextParams)) -> String {
        let server = LoctreeServer::new();
        let mut params = params_for(project);
        mutate(&mut params);
        server.context(Parameters(params)).await
    }

    #[tokio::test]
    async fn context_tool_returns_valid_json() {
        let project = fixture_project();
        let output = context_output(project.path(), |_| {}).await;

        serde_json::from_str::<serde_json::Value>(&output).expect("context output should parse");
    }

    #[test]
    fn context_receipt_uses_snapshot_git_metadata_not_caller_root() {
        let scanned = fixture_project();
        let caller = fixture_project();
        let mut snapshot = Snapshot::new(vec![scanned.path().display().to_string()]);
        snapshot.metadata.git_repo = Some("scanned-repo".to_string());
        snapshot.metadata.git_owner_repo = Some("Org/scanned-repo".to_string());
        snapshot.metadata.git_branch = Some("feature/scanned".to_string());
        snapshot.metadata.git_commit = Some("abc1234".to_string());
        snapshot.metadata.git_scan_id = Some("feature/scanned@abc1234".to_string());

        let receipt =
            LoctreeServer::context_receipt_payload("ctx-test", caller.path(), &snapshot, true);

        assert_eq!(
            receipt["snapshot"]["git"]["repo"].as_str(),
            Some("scanned-repo")
        );
        assert_eq!(
            receipt["snapshot"]["git"]["owner_repo"].as_str(),
            Some("Org/scanned-repo")
        );
        assert_eq!(
            receipt["snapshot"]["git"]["scan_id"].as_str(),
            Some("feature/scanned@abc1234")
        );
        assert_eq!(
            receipt["snapshot"]["roots"][0].as_str(),
            Some(scanned.path().to_str().expect("utf8 temp path"))
        );
    }

    #[tokio::test]
    async fn slice_consumer_coverage_survives_tool_serialization() {
        for (barrel, unrelated, expected_status) in [
            ("export { a as alias } from './target';", "", "modeled"),
            (
                "export { a as alias } from './target';",
                "export { missing } from './absent';",
                "modeled",
            ),
            (
                "export * from './target'; export { missing } from './absent';",
                "",
                "partial",
            ),
        ] {
            let project = TempDir::new().expect("project");
            for (path, source) in [
                ("target.ts", "export const a = 1;"),
                ("barrel.ts", barrel),
                (
                    "user.ts",
                    "import { alias, a } from './barrel'; console.log(alias, a);",
                ),
                ("unrelated.ts", unrelated),
            ] {
                fs::write(project.path().join(path), source).expect("fixture source");
            }
            let server = LoctreeServer::new();
            let output = server
                .slice(Parameters(SliceParams {
                    project: project.path().display().to_string(),
                    force_no_git: true,
                    file: Some("target.ts".to_string()),
                    consumers: true,
                    no_consumers: false,
                    depth: Some(1),
                    rescan: false,
                    files: None,
                    expand_macros: false,
                }))
                .await;
            let value: Value = serde_json::from_str(&output).expect("slice tool JSON");
            let coverage = &value["consumer_coverage"];
            assert_eq!(coverage["status"], expected_status, "{output}");
            assert_eq!(coverage["compiler_complete"], false);
            assert!(
                value["files"]
                    .as_array()
                    .expect("files")
                    .iter()
                    .any(|row| row["path"] == "user.ts" && row["depth"] == 2),
                "{output}"
            );
            let diagnostics = coverage["diagnostics"].as_array().expect("diagnostics");
            if barrel.contains("absent") || !unrelated.is_empty() {
                assert!(
                    diagnostics
                        .iter()
                        .any(|row| row["reason"] == "unresolved_reexports"
                            && row["scope"] == "snapshot_global"
                            && row["count"] == 1),
                    "{output}"
                );
            }
            if barrel.contains("export *") {
                assert!(
                    diagnostics
                        .iter()
                        .any(|row| row["reason"] == "wildcard_reexports"
                            && row["scope"] == "target_reachable"
                            && row["count"] == 1),
                    "{output}"
                );
            } else {
                assert!(
                    diagnostics
                        .iter()
                        .all(|row| row["scope"] == "snapshot_global"),
                    "{output}"
                );
            }
        }
    }

    #[tokio::test]
    async fn slice_refreshes_when_existing_file_is_missing_from_cached_snapshot() {
        let project = fixture_project();
        let server = LoctreeServer::new();

        let initial = server.context(Parameters(params_for(project.path()))).await;
        serde_json::from_str::<serde_json::Value>(&initial).expect("prime snapshot");

        fs::write(
            project.path().join("CONTRIBUTING.md"),
            "# Contributor Guide\n",
        )
        .expect("write markdown after initial snapshot");

        let output = server
            .slice(Parameters(SliceParams {
                project: project.path().display().to_string(),
                force_no_git: true,
                file: Some("CONTRIBUTING.md".to_string()),
                consumers: false,
                no_consumers: false,
                depth: None,
                rescan: false,
                files: None,
                expand_macros: false,
            }))
            .await;

        let value: serde_json::Value =
            serde_json::from_str(&output).expect("slice output should be valid JSON after retry");
        assert_eq!(value["target"], "CONTRIBUTING.md");
        assert!(
            value["files"]
                .as_array()
                .expect("files array")
                .iter()
                .any(|file| file["path"] == "CONTRIBUTING.md"),
            "existing file missing from cached snapshot should trigger a fresh scan and retry: {output}"
        );
    }

    #[tokio::test]
    async fn slice_returns_core_for_explicit_file_excluded_by_loctignore() {
        let project = fixture_project();
        let server = LoctreeServer::new();
        fs::create_dir_all(project.path().join("fixtures")).expect("create fixtures dir");
        fs::write(project.path().join(".loctignore"), "fixtures/\n").expect("write loctignore");
        fs::write(
            project.path().join("fixtures/local.rs"),
            "pub fn fixture_only() {}\n",
        )
        .expect("write ignored fixture");

        let initial = server.context(Parameters(params_for(project.path()))).await;
        serde_json::from_str::<serde_json::Value>(&initial).expect("prime snapshot");

        let output = server
            .slice(Parameters(SliceParams {
                project: project.path().display().to_string(),
                force_no_git: true,
                file: Some("fixtures/local.rs".to_string()),
                consumers: false,
                no_consumers: false,
                depth: None,
                rescan: false,
                files: None,
                expand_macros: false,
            }))
            .await;

        let value: serde_json::Value =
            serde_json::from_str(&output).expect("ignored explicit fixture should still JSON");
        assert_eq!(value["target"], "fixtures/local.rs");
        assert_eq!(value["files"][0]["path"], "fixtures/local.rs");
        assert_eq!(value["files"][0]["source"], "disk_explicit_fallback");
        assert!(
            value["snapshot_exclusion"]
                .as_str()
                .unwrap_or_default()
                .contains("detected exclusion: ignored by .loctignore:1 pattern `fixtures/`"),
            "fallback should explain why the slice is core-only: {output}"
        );
    }

    #[tokio::test]
    async fn impact_returns_named_fallback_for_explicit_file_excluded_by_loctignore() {
        // `impact` claims destructive authority, so it refuses to answer when the
        // installed `loct` and this `loctree-mcp` disagree on bundle identity. On a
        // Living Tree that disagreement is routine: the checked-out worktree is
        // dirty, so `loct` reports `<version>.dirty` while a freshly compiled MCP
        // reports the clean id. That guard firing is correct behaviour, not a
        // regression — assert it and stop, instead of failing on the fallback
        // assertions below which only apply once authority is granted.
        let bundle = bundle_diagnostic();
        if bundle.status != BundleCompatibility::Compatible {
            eprintln!(
                "skipping: bundle authority refused ({:?}); rebuild/install loct from a clean tree to exercise the fallback path",
                bundle.status
            );
            return;
        }

        let project = fixture_project();
        let server = LoctreeServer::new();
        fs::create_dir_all(project.path().join("fixtures")).expect("create fixtures dir");
        fs::write(project.path().join(".loctignore"), "fixtures/\n").expect("write loctignore");
        fs::write(
            project.path().join("fixtures/local.rs"),
            "pub fn fixture_only() {}\n",
        )
        .expect("write ignored fixture");

        let initial = server.context(Parameters(params_for(project.path()))).await;
        serde_json::from_str::<serde_json::Value>(&initial).expect("prime snapshot");

        let output = server
            .impact(Parameters(ImpactParams {
                compact: false,
                project: project.path().display().to_string(),
                force_no_git: true,
                file: "fixtures/local.rs".to_string(),
                depth: None,
            }))
            .await;

        let value: serde_json::Value =
            serde_json::from_str(&output).expect("ignored explicit impact should still JSON");
        assert_eq!(value["file"], "fixtures/local.rs");
        assert_eq!(value["risk_level"], "unknown");
        assert_eq!(value["safe_to_delete"], false);
        assert_eq!(value["direct_consumers"]["count"], 0);
        assert_eq!(value["transitive_consumers"]["count"], 0);
        assert_eq!(
            value["fallback_read"]["files"][0]["path"],
            "fixtures/local.rs"
        );
        assert_eq!(
            value["fallback_read"]["files"][0]["source"],
            "disk_explicit_fallback"
        );
        assert!(
            value["snapshot_exclusion"]
                .as_str()
                .unwrap_or_default()
                .contains("detected exclusion: ignored by .loctignore:1 pattern `fixtures/`"),
            "fallback should explain why impact is core-only: {output}"
        );
    }

    #[tokio::test]
    async fn slice_prefers_exact_repo_relative_file_over_fixture_suffix() {
        let project = fixture_project();
        let server = LoctreeServer::new();

        fs::write(project.path().join("Makefile"), "root:\n\t@echo root\n")
            .expect("write root Makefile");
        fs::create_dir_all(project.path().join("scripts")).expect("create root scripts dir");
        fs::write(
            project.path().join("scripts/version-bump.sh"),
            "#!/usr/bin/env bash\necho root\n",
        )
        .expect("write root version script");

        fs::create_dir_all(project.path().join("loctree-rs/tests/fixtures/make_rich"))
            .expect("create nested make fixture dir");
        fs::write(
            project
                .path()
                .join("loctree-rs/tests/fixtures/make_rich/Makefile"),
            "fixture:\n\t@echo fixture\n",
        )
        .expect("write fixture Makefile");
        fs::create_dir_all(
            project
                .path()
                .join("loctree-rs/tests/fixtures/shell_rich/scripts"),
        )
        .expect("create nested shell fixture dir");
        fs::write(
            project
                .path()
                .join("loctree-rs/tests/fixtures/shell_rich/scripts/version-bump.sh"),
            "#!/usr/bin/env bash\necho fixture\n",
        )
        .expect("write fixture version script");

        let initial = server.context(Parameters(params_for(project.path()))).await;
        serde_json::from_str::<serde_json::Value>(&initial).expect("prime snapshot");

        let make_output = server
            .slice(Parameters(SliceParams {
                project: project.path().display().to_string(),
                force_no_git: true,
                file: Some("Makefile".to_string()),
                consumers: false,
                no_consumers: false,
                depth: None,
                rescan: false,
                files: None,
                expand_macros: false,
            }))
            .await;
        let make_value: serde_json::Value =
            serde_json::from_str(&make_output).expect("Makefile slice output should be JSON");
        assert_eq!(make_value["files"][0]["path"], "Makefile");

        let script_output = server
            .slice(Parameters(SliceParams {
                project: project.path().display().to_string(),
                force_no_git: true,
                file: Some("scripts/version-bump.sh".to_string()),
                consumers: false,
                no_consumers: false,
                depth: None,
                rescan: false,
                files: None,
                expand_macros: false,
            }))
            .await;
        let script_value: serde_json::Value =
            serde_json::from_str(&script_output).expect("script slice output should be JSON");
        assert_eq!(script_value["files"][0]["path"], "scripts/version-bump.sh");
    }

    #[tokio::test]
    async fn slice_exposes_core_symbols_authority_and_suggested_next() {
        let project = fixture_project();
        let server = LoctreeServer::new();

        let initial = server.context(Parameters(params_for(project.path()))).await;
        serde_json::from_str::<serde_json::Value>(&initial).expect("prime snapshot");

        let output = server
            .slice(Parameters(SliceParams {
                project: project.path().display().to_string(),
                force_no_git: true,
                file: Some("src/lib.rs".to_string()),
                consumers: true,
                no_consumers: false,
                depth: None,
                rescan: false,
                files: None,
                expand_macros: false,
            }))
            .await;
        let value: Value = serde_json::from_str(&output).expect("slice output JSON");

        assert!(
            value["core_symbols"]
                .as_array()
                .expect("core_symbols array")
                .iter()
                .any(|symbol| {
                    symbol["name"] == "public_entry"
                        && symbol["file"] == "src/lib.rs"
                        && symbol["line"] == 3
                        && symbol["authority"] == "LoctreeDerived"
                }),
            "MCP slice should expose core symbols with file:line authority: {output}"
        );
        assert!(
            value["authority_labels"]
                .as_array()
                .expect("authority_labels array")
                .iter()
                .any(|label| label == "LoctreeDerived"),
            "MCP slice should expose authority labels: {output}"
        );
        assert!(
            value["suggested_next"]
                .as_array()
                .expect("suggested_next")
                .iter()
                .any(|step| step["command"] == "loct occurrences 'public_entry' --json"),
            "MCP slice should suggest concrete next commands: {output}"
        );
    }

    #[tokio::test]
    async fn focus_exposes_core_symbols_consumers_and_suggested_next() {
        let project = fixture_project();
        let server = LoctreeServer::new();
        fs::create_dir_all(project.path().join("src/feature")).expect("create feature dir");
        fs::write(
            project.path().join("src/feature/index.ts"),
            "export function feature_entry() { return 42; }\n",
        )
        .expect("write feature index");
        fs::write(
            project.path().join("src/app.ts"),
            "import { feature_entry } from './feature';\nfeature_entry();\n",
        )
        .expect("write app consumer");

        let initial = server.context(Parameters(params_for(project.path()))).await;
        serde_json::from_str::<serde_json::Value>(&initial).expect("prime snapshot");

        let output = server
            .focus(Parameters(FocusParams {
                project: project.path().display().to_string(),
                force_no_git: true,
                directory: "src/feature".to_string(),
                consumers: true,
                no_consumers: false,
                depth: None,
                rescan: false,
                expand_macros: false,
            }))
            .await;
        let value: Value = serde_json::from_str(&output).expect("focus output JSON");

        assert!(
            value["core_symbols"]
                .as_array()
                .expect("core_symbols")
                .iter()
                .any(|symbol| {
                    symbol["name"] == "feature_entry"
                        && symbol["file"] == "src/feature/index.ts"
                        && symbol["line"] == 1
                }),
            "MCP focus should expose core symbols in the focused directory: {output}"
        );
        assert!(
            value["module_consumers"]
                .as_array()
                .expect("module_consumers")
                .iter()
                .any(|consumer| consumer["path"] == "src/app.ts"),
            "MCP focus should expose pathful module consumer entries: {output}"
        );
        assert!(
            value["suggested_next"]
                .as_array()
                .expect("suggested_next")
                .iter()
                .any(|step| step["command"] == "loct occurrences 'feature_entry' --json"),
            "MCP focus should suggest concrete next commands: {output}"
        );
    }

    #[tokio::test]
    async fn follow_cycles_returns_deduped_pathful_chains() {
        let project = tempfile::tempdir().expect("create cycle project");
        fs::create_dir_all(project.path().join("src")).expect("create src");
        fs::write(
            project.path().join("src/a.ts"),
            "import { b } from './b';\nexport const a = b;\n",
        )
        .expect("write a.ts");
        fs::write(
            project.path().join("src/b.ts"),
            "import { a } from './a';\nexport const b = a;\n",
        )
        .expect("write b.ts");

        let server = LoctreeServer::new();
        let initial = server.context(Parameters(params_for(project.path()))).await;
        serde_json::from_str::<serde_json::Value>(&initial).expect("prime snapshot");

        let output = server
            .follow(Parameters(FollowParams {
                project: project.path().display().to_string(),
                force_no_git: true,
                scope: "cycles".to_string(),
                handler: None,
                limit: None,
                class: None,
                offset: 0,
            }))
            .await;
        let value: Value = serde_json::from_str(&output).expect("follow output JSON");
        let signals = value["trails"]["cycles"]["signals"]
            .as_array()
            .expect("cycle signals");
        let mut seen = std::collections::HashSet::new();
        for signal in signals {
            let chain = signal["chain"].as_array().expect("cycle chain");
            assert!(
                chain
                    .iter()
                    .all(|node| node.as_str().is_some_and(|path| path.starts_with("src/"))),
                "cycle chains should use repo-relative paths, not bare names: {output}"
            );
            let key = chain
                .iter()
                .filter_map(|node| node.as_str())
                .collect::<Vec<_>>()
                .join(" -> ");
            assert!(
                seen.insert(key.clone()),
                "duplicate cycle chain {key}: {output}"
            );
        }
    }

    #[tokio::test]
    async fn tagmap_first_page_prefers_identity_and_collapses_context() {
        let project = tempfile::TempDir::new().expect("tagmap fixture");
        for (name, source) in [
            (
                "aaa_context.py",
                include_str!("../../loctree-rs/tests/fixtures/tagmap_discovery/aaa_context.py"),
            ),
            (
                "bbb_import.py",
                include_str!("../../loctree-rs/tests/fixtures/tagmap_discovery/bbb_import.py"),
            ),
            (
                "zzz_owner.py",
                include_str!("../../loctree-rs/tests/fixtures/tagmap_discovery/zzz_owner.py"),
            ),
        ] {
            fs::write(project.path().join(name), source).expect("write tagmap fixture");
        }
        let server = LoctreeServer::new();
        for (keyword, limit) in [
            ("glyph", 2),
            ("lunar-key", 1),
            ("GLYPH-ENGINE", 1),
            ("RenderGlyph", 1),
            ("notpresentatall987", 1),
            ("glyph", 0),
        ] {
            let output = server
                .find(Parameters(FindParams {
                    locations_only: false,
                    full: false,
                    preset: None,
                    exclude_tests: false,
                    with_aicx: false,
                    aicx_project: None,
                    project: project.path().display().to_string(),
                    force_no_git: true,
                    name: keyword.to_string(),
                    mode: "tagmap".to_string(),
                    limit: Some(limit),
                    lang: None,
                    exported_only: false,
                    dead_only: false,
                    min_score: None,
                    similar: None,
                    file: None,
                    whole_token: false,
                    no_generated: false,
                    group_by_file: false,
                    count_only: false,
                    offset: 0,
                    query: None,
                    files: None,
                    expand_macros: false,
                }))
                .await;
            let value: serde_json::Value = serde_json::from_str(&output).expect("tagmap JSON");
            let facts = value["facts"]["matches"].as_array().expect("facts");
            let snapshot = server
                .get_snapshot(
                    project.path(),
                    SnapshotLoadOptions {
                        force_no_git: true,
                        ..Default::default()
                    },
                )
                .await
                .expect("fixture snapshot");
            let expected = collect_tagmap_facts(&snapshot.files, keyword);
            assert_eq!(value["facts"]["count"], expected.len());
            assert_eq!(
                facts,
                &expected.iter().take(limit).cloned().collect::<Vec<_>>()
            );
            assert_eq!(
                value["facts"]["omitted_by_limit"].as_u64().unwrap_or(0),
                expected.len().saturating_sub(limit) as u64
            );
            match keyword {
                "glyph" if limit > 0 => {
                    assert!(
                        facts.iter().any(|f| f["name"] == "glyph_engine"),
                        "{output}"
                    );
                    assert!(
                        facts
                            .iter()
                            .any(|f| f["kind"] == "import-source" || f["kind"] == "import-symbol"),
                        "{output}"
                    );
                }
                "lunar-key" => {
                    assert_eq!(value["facts"]["count"], 1, "{output}");
                    assert_eq!(facts[0]["kind"], "symbol-usage-context");
                    assert_eq!(facts[0]["confidence"], "low");
                }
                "GLYPH-ENGINE" => assert_eq!(facts[0]["name"], "glyph_engine"),
                "RenderGlyph" => assert_eq!(facts[0]["kind"], "import-symbol"),
                _ => assert!(facts.is_empty(), "{output}"),
            }
        }
    }

    #[tokio::test]
    async fn tagmap_recalls_symbols_with_dash_underscore_normalization() {
        let project = fixture_project();
        let server = LoctreeServer::new();

        let initial = server.context(Parameters(params_for(project.path()))).await;
        serde_json::from_str::<serde_json::Value>(&initial).expect("prime snapshot");

        let output = server
            .find(Parameters(FindParams {
                locations_only: false,
                full: false,
                preset: None,
                exclude_tests: false,
                with_aicx: false,
                aicx_project: None,
                project: project.path().display().to_string(),
                force_no_git: true,
                name: "public-entry".to_string(),
                mode: "tagmap".to_string(),
                limit: Some(20),
                lang: None,
                exported_only: false,
                dead_only: false,
                min_score: None,
                similar: None,
                file: None,
                whole_token: false,
                no_generated: false,
                group_by_file: false,
                count_only: false,
                offset: 0,
                query: None,
                files: None,
                expand_macros: false,
            }))
            .await;

        let value: serde_json::Value =
            serde_json::from_str(&output).expect("tagmap output should be valid JSON");
        assert!(
            value["facts"]["matches"]
                .as_array()
                .expect("facts matches array")
                .iter()
                .any(|item| {
                    item["kind"] == "export"
                        && item["file"] == "src/lib.rs"
                        && item["name"] == "public_entry"
                }),
            "tagmap should recall exported symbols, including dash/underscore query variants: {output}"
        );
    }

    #[tokio::test]
    async fn tagmap_recalls_exact_indexed_local_symbol_terms() {
        let project = fixture_project();
        let server = LoctreeServer::new();

        fs::write(
            project.path().join("src/receipt.rs"),
            r#"pub fn context_receipt_payload() -> &'static str {
    "receipt"
}"#,
        )
        .expect("write receipt module");
        fs::write(
            project.path().join("src/lib.rs"),
            r#"pub mod foo;
pub mod receipt;

pub fn public_entry() {
    foo::helper();
}"#,
        )
        .expect("rewrite lib.rs");

        let initial = server.context(Parameters(params_for(project.path()))).await;
        serde_json::from_str::<serde_json::Value>(&initial).expect("prime snapshot");

        let output = server
            .find(Parameters(FindParams {
                locations_only: false,
                full: false,
                preset: None,
                exclude_tests: false,
                with_aicx: false,
                aicx_project: None,
                project: project.path().display().to_string(),
                force_no_git: true,
                name: "context_receipt_payload".to_string(),
                mode: "tagmap".to_string(),
                limit: Some(20),
                lang: None,
                exported_only: false,
                dead_only: false,
                min_score: None,
                similar: None,
                file: None,
                whole_token: false,
                no_generated: false,
                group_by_file: false,
                count_only: false,
                offset: 0,
                query: None,
                files: None,
                expand_macros: false,
            }))
            .await;

        let value: serde_json::Value =
            serde_json::from_str(&output).expect("tagmap output should be valid JSON");
        assert!(
            value["facts"]["matches"]
                .as_array()
                .expect("facts matches array")
                .iter()
                .any(|item| {
                    item["kind"] == "export"
                        && item["file"] == "src/receipt.rs"
                        && item["name"] == "context_receipt_payload"
                }),
            "tagmap should recall exact indexed source terms surfaced by snapshot facts: {output}"
        );
    }

    #[tokio::test]
    async fn where_symbol_can_narrow_to_file_and_prefer_signature_context() {
        let project = fixture_project();
        let server = LoctreeServer::new();

        fs::write(
            project.path().join("src/handler.rs"),
            r#"pub async fn find() -> &'static str {
    "handler"
}

pub fn find_helper() -> &'static str {
    "helper"
}"#,
        )
        .expect("write handler");
        fs::write(
            project.path().join("src/other.rs"),
            r#"pub async fn find() -> &'static str {
    "other"
}"#,
        )
        .expect("write other");
        fs::write(
            project.path().join("src/lib.rs"),
            r#"pub mod handler;
pub mod other;

pub fn public_entry() {
    let _ = handler::find_helper();
}"#,
        )
        .expect("rewrite lib.rs");

        let initial = server.context(Parameters(params_for(project.path()))).await;
        serde_json::from_str::<serde_json::Value>(&initial).expect("prime snapshot");

        let output = server
            .find(Parameters(FindParams {
                locations_only: false,
                full: false,
                preset: None,
                exclude_tests: false,
                with_aicx: false,
                aicx_project: None,
                project: project.path().display().to_string(),
                force_no_git: true,
                name: "async fn find".to_string(),
                mode: "where-symbol".to_string(),
                limit: Some(20),
                lang: None,
                exported_only: false,
                dead_only: false,
                min_score: None,
                similar: None,
                file: Some("src/handler.rs".to_string()),
                whole_token: false,
                no_generated: false,
                group_by_file: false,
                count_only: false,
                offset: 0,
                query: None,
                files: None,
                expand_macros: false,
            }))
            .await;

        let value: serde_json::Value =
            serde_json::from_str(&output).expect("where-symbol output should be valid JSON");
        let results = value["results"].as_array().expect("results array");
        assert!(
            !results.is_empty(),
            "file-scoped signature query should return at least one result: {output}"
        );
        assert!(
            results.iter().all(|item| item["file"] == "src/handler.rs"),
            "file filter should remove same-name symbols in other files: {output}"
        );
        // An exact Rust declaration should outrank a longer name with the same prefix.
        assert_eq!(
            results[0]["context"].as_str().unwrap_or_default(),
            "fn find",
            "signature-shaped query should prefer the exact symbol anchor over substring matches: {output}"
        );
    }

    #[tokio::test]
    async fn cursor_preset_accepts_omitted_name_and_preserves_results_without_history() {
        let project = fixture_project();
        let server = LoctreeServer::new();
        fs::write(
            project.path().join("src/Surface.swift"),
            "class CursorHost: NSHostingView<Text> { override func cursorUpdate(with event: NSEvent) {} }\nlet view = NSHostingView(rootView: Text(\"view\"))\n",
        ).expect("production source");
        fs::create_dir(project.path().join("AppUITests")).expect("test target");
        fs::write(
            project.path().join("AppUITests/Helpers.swift"),
            "func cursorUpdate() {}\n",
        )
        .expect("test helper");
        for mode in [None, Some("regex"), Some("symbols")] {
            let mut request = serde_json::json!({
                "project": project.path(), "force_no_git": true, "preset": "cursor",
                "exclude_tests": true, "with_aicx": true,
            });
            if let Some(mode) = mode {
                request["mode"] = serde_json::json!(mode);
            }
            let params = serde_json::from_value::<FindParams>(request).expect("find preset schema");
            let output = server.find(Parameters(params)).await;
            let response: serde_json::Value = serde_json::from_str(&output).expect("find response");
            assert_eq!(response["aicx_status"]["ok"], false, "{output}");
            assert!(response["aicx_status"]["error"].is_string());
            assert_eq!(
                response["surface_authority"]["wrapper_bypasses"][0]["callsites"][0]["line"], 2,
                "{output}"
            );
            if mode != Some("symbols") {
                assert_eq!(response["matches"]["files_matched"], 1, "{output}");
                assert_eq!(response["matches"]["tests_skipped"], 1, "{output}");
            } else {
                assert!(
                    response["symbol_matches"]["matches"]
                        .as_array()
                        .is_some_and(|items| !items.is_empty())
                );
                assert!(
                    !response["symbol_matches"]
                        .to_string()
                        .contains("AppUITests")
                );
            }
        }
    }

    #[tokio::test]
    async fn find_param_parity_literal_mode_returns_occurrence_role_truth_at_cli_parity() {
        // The exampleapp `utterance_id` failure class: a local binding plus an
        // increment plus a struct-field emission buried inside a function body.
        // `find` (AST/tagmap) misses the locals; the literal mode must see them.
        let project = fixture_project();
        let server = LoctreeServer::new();

        let source = r#"pub fn process() {
    let mut utterance_id = 0;
    utterance_id += 1;
    let _evt = Event { utterance_id };
    let _ = utterance_id;
}
"#;
        fs::write(project.path().join("src/scribe.rs"), source).expect("write scribe.rs");
        fs::write(
            project.path().join("src/lib.rs"),
            "pub mod foo;\npub mod scribe;\n",
        )
        .expect("rewrite lib.rs");

        let initial = server.context(Parameters(params_for(project.path()))).await;
        serde_json::from_str::<serde_json::Value>(&initial).expect("prime snapshot");

        let output = server
            .find(Parameters(FindParams {
                locations_only: false,
                full: true, // detail contract: the preview carries counts only
                preset: None,
                exclude_tests: false,
                with_aicx: false,
                aicx_project: None,
                project: project.path().display().to_string(),
                force_no_git: true,
                name: "utterance_id".to_string(),
                mode: "literal".to_string(),
                limit: None,
                lang: None,
                exported_only: false,
                dead_only: false,
                min_score: None,
                similar: None,
                file: None,
                whole_token: false,
                no_generated: false,
                group_by_file: false,
                count_only: false,
                offset: 0,
                query: None,
                files: None,
                expand_macros: false,
            }))
            .await;

        let value: serde_json::Value =
            serde_json::from_str(&output).expect("literal output should be valid JSON");
        assert_eq!(value["mode"], "literal", "mode echo: {output}");
        assert_eq!(value["matches"]["source"], "literal");
        assert_eq!(value["matches"]["query_kind"], "identifier");
        assert_eq!(value["matches"]["match_mode"], "identifier_boundary");
        assert!(
            value["matches"]["coverage_line"]
                .as_str()
                .is_some_and(|line| line.contains("scanned")),
            "literal response should expose CLI coverage text: {output}"
        );
        assert!(
            value["matches"]["scope"]["files_scanned"]
                .as_u64()
                .is_some_and(|count| count > 0),
            "literal response should expose scan scope stats: {output}"
        );

        let occ = value["matches"]["occurrences"]
            .as_array()
            .expect("occurrences array");
        // 4 literal sites: binding, increment, field shorthand, plain read.
        assert_eq!(occ.len(), 4, "expected 4 literal occurrences: {output}");
        assert_eq!(value["total"], 4);
        assert!(
            occ.iter().all(|o| o["source"] == "literal"
                && o["matched_text"] == "utterance_id"
                && o["file"] == "src/scribe.rs"),
            "every occurrence is literal evidence in scribe.rs: {output}"
        );
        let kinds: Vec<&str> = occ
            .iter()
            .map(|o| o["occurrence_kind"].as_str().unwrap_or_default())
            .collect();
        assert_eq!(
            kinds,
            vec![
                "definition_like",
                "mutation_like",
                "field_emit_like",
                // `let _ = utterance_id;` is an honest `identifier` read now,
                // no longer a blanket `unknown`.
                "identifier"
            ],
            "single-line classification rides along on every occurrence: {output}"
        );
        let roles: Vec<&str> = occ
            .iter()
            .map(|o| o["match_role"].as_str().unwrap_or_default())
            .collect();
        assert_eq!(
            roles,
            vec!["local_binding", "mutation", "field_emission", "reference"],
            "MCP literal mode must expose the compact role contract: {output}"
        );
        let confidences: Vec<&str> = occ
            .iter()
            .map(|o| o["confidence"].as_str().unwrap_or_default())
            .collect();
        assert_eq!(
            confidences,
            vec!["high", "high", "high", "medium"],
            "MCP literal mode must expose role confidence: {output}"
        );
        assert!(
            occ.iter()
                .all(|o| o["scope_classification"] == "production"),
            "MCP literal mode must expose file-scope classification per occurrence: {output}"
        );
        let suggested_next = value["matches"]["suggested_next"]
            .as_array()
            .expect("suggested_next array");
        assert!(
            suggested_next
                .iter()
                .any(|s| s["command"] == "loct body 'utterance_id' --json"),
            "MCP literal mode should carry CLI suggested-next body command: {output}"
        );
        assert!(
            suggested_next
                .iter()
                .any(|s| s["command"] == "loct slice 'src/scribe.rs'"),
            "MCP literal mode should carry CLI suggested-next slice command: {output}"
        );

        // Parity contract: the MCP surface must equal the shared scanner run over
        // the same bytes. This is what guarantees `find(mode=literal)` never
        // drifts from `loct occurrences` / `loct find --literal`.
        let mut expected = loctree::analyzer::occurrences::scan_files_with(
            [("src/scribe.rs", source)],
            "utterance_id",
            ScanOptions::default(),
        );
        expected.apply_report(ReportOptions {
            group_by_file: false,
            count_only: false,
            offset: 0,
            limit: None,
        });
        let mut expected_json =
            serde_json::to_value(&expected).expect("serialize expected OccurrenceResults");
        // Align project-wide accounting to the actual MCP fixture. The direct
        // scanner oracle intentionally receives only the one source file whose
        // occurrence rows are compared below.
        if let Some(obj) = expected_json.as_object_mut()
            && let Some(real_obj) = value["matches"].as_object()
        {
            if let Some(cov) = real_obj.get("coverage_line") {
                obj.insert("coverage_line".to_string(), cov.clone());
            }
            if let Some(scope) = real_obj.get("scope") {
                obj.insert("scope".to_string(), scope.clone());
            }
            if let Some(universe) = real_obj.get("universe") {
                obj.insert("universe".to_string(), universe.clone());
            }
        }
        // The MCP surface now runs the same
        // `enrich_with_snapshot` pass the CLI applies, so snapshot-joined
        // fields exist on top of the raw scanner rows. Assert the enrichment
        // is present, then strip those keys and byte-compare the scanner core.
        let mut actual = value["matches"].clone();
        assert!(
            actual.get("file_context").is_some(),
            "MCP literal mode must carry snapshot enrichment (file_context): {output}"
        );
        assert!(
            actual["occurrences"]
                .as_array()
                .is_some_and(|rows| rows.iter().any(|o| o.get("enclosing_symbol").is_some())),
            "MCP literal mode must carry per-occurrence enrichment: {output}"
        );
        if let Some(obj) = actual.as_object_mut() {
            obj.remove("file_context");
        }
        if let Some(rows) = actual["occurrences"].as_array_mut() {
            for row in rows {
                if let Some(o) = row.as_object_mut() {
                    o.remove("enclosing_facts");
                    o.remove("enclosing_symbol");
                    o.remove("resolved_definition");
                }
            }
        }
        assert_eq!(
            actual, expected_json,
            "MCP matches (minus enrichment) must be byte-for-byte identical to the shared scanner output"
        );
    }

    #[tokio::test]
    async fn find_literal_mode_honors_file_scope_and_reports_range() {
        let project = fixture_project();
        let server = LoctreeServer::new();

        fs::write(
            project.path().join("src/styles.css"),
            ".checkout-success { color: var(--checkout-success); }\n",
        )
        .expect("write styles");
        fs::write(
            project.path().join("src/other.css"),
            ".checkout-success { opacity: 1; }\n",
        )
        .expect("write other");

        let initial = server.context(Parameters(params_for(project.path()))).await;
        serde_json::from_str::<serde_json::Value>(&initial).expect("prime snapshot");

        let output = server
            .find(Parameters(FindParams {
                locations_only: false,
                full: true,
                preset: None,
                exclude_tests: false,
                with_aicx: false,
                aicx_project: None,
                project: project.path().display().to_string(),
                force_no_git: true,
                name: "checkout-success".to_string(),
                mode: "literal".to_string(),
                limit: None,
                lang: None,
                exported_only: false,
                dead_only: false,
                min_score: None,
                similar: None,
                file: Some("src/styles.css".to_string()),
                whole_token: false,
                no_generated: false,
                group_by_file: false,
                count_only: false,
                offset: 0,
                query: None,
                files: None,
                expand_macros: false,
            }))
            .await;

        let value: serde_json::Value =
            serde_json::from_str(&output).expect("literal output should be valid JSON");
        assert_eq!(value["file_filter"], "src/styles.css");
        let lit = &value["matches"];
        assert_eq!(lit["files_matched"], 1);
        assert_eq!(lit["total"], 2);
        let occ = lit["occurrences"].as_array().expect("occurrences array");
        assert!(
            occ.iter().all(|o| o["file"] == "src/styles.css"),
            "file-scoped literal mode must not leak sibling files: {output}"
        );
        assert_eq!(occ[0]["line"], 1);
        assert_eq!(occ[0]["column"], 2);
        assert_eq!(occ[0]["range"]["start"]["line"], 1);
        assert_eq!(occ[0]["range"]["start"]["column"], 2);
        assert_eq!(occ[0]["range"]["end"]["column"], 18);
    }

    #[tokio::test]
    async fn find_literal_mode_expands_agent_pipe_or_to_multi_literal() {
        // Agent anti-grep surface: find(mode=literal, name="A|B") must OR exact
        // literals via the shared engine — not fixed_string-search the pipe.
        let project = fixture_project();
        let server = LoctreeServer::new();

        fs::write(
            project.path().join("src/runtime.rs"),
            "fn global_async_runtime() {}\nfn get_tokio_runtime() {}\n",
        )
        .expect("write runtime.rs");
        fs::write(
            project.path().join("src/lib.rs"),
            "pub mod foo;\npub mod runtime;\n",
        )
        .expect("rewrite lib.rs");

        let initial = server.context(Parameters(params_for(project.path()))).await;
        serde_json::from_str::<serde_json::Value>(&initial).expect("prime snapshot");

        let output = server
            .find(Parameters(FindParams {
                locations_only: false,
                full: true, // detail contract: literal_trust and rows live behind full=true
                preset: None,
                exclude_tests: false,
                with_aicx: false,
                aicx_project: None,
                project: project.path().display().to_string(),
                force_no_git: true,
                name: "global_async_runtime|get_tokio_runtime".to_string(),
                mode: "literal".to_string(),
                limit: None,
                lang: None,
                exported_only: false,
                dead_only: false,
                min_score: None,
                similar: None,
                file: None,
                whole_token: false,
                no_generated: false,
                group_by_file: false,
                count_only: false,
                offset: 0,
                query: None,
                files: None,
                expand_macros: false,
            }))
            .await;

        let value: serde_json::Value =
            serde_json::from_str(&output).expect("multi-literal output should be valid JSON");
        assert_eq!(value["mode"], "literal");
        assert_eq!(
            value["matches"]["match_mode"], "multi_literal",
            "pipe OR must set multi_literal match_mode: {output}"
        );
        assert_eq!(
            value["literal_trust"]["multi_literal"], true,
            "literal_trust.multi_literal must be true: {output}"
        );
        let total = value["total"].as_u64().unwrap_or(0);
        assert!(
            total >= 2,
            "expected both pattern hits, got total={total}: {output}"
        );
        let texts: Vec<&str> = value["matches"]["occurrences"]
            .as_array()
            .expect("occurrences")
            .iter()
            .filter_map(|o| o["matched_text"].as_str())
            .collect();
        assert!(
            texts.contains(&"global_async_runtime"),
            "missing first pattern: {output}"
        );
        assert!(
            texts.contains(&"get_tokio_runtime"),
            "missing second pattern: {output}"
        );
        // Engine parity: MCP multi-literal equals direct shared multi scan.
        let expected = loctree::analyzer::occurrences::scan_files_for_literal_query(
            &[(
                "src/runtime.rs",
                "fn global_async_runtime() {}\nfn get_tokio_runtime() {}\n",
            )],
            "global_async_runtime|get_tokio_runtime",
            ScanOptions::default(),
            FileScope { file: None },
        );
        assert_eq!(
            value["matches"]["match_mode"],
            serde_json::to_value(expected.match_mode).unwrap(),
            "MCP multi-literal match_mode must match engine"
        );
        assert_eq!(
            value["matches"]["total"].as_u64().unwrap(),
            expected.total as u64,
            "MCP total must match engine multi-literal total"
        );
    }

    #[tokio::test]
    async fn find_literal_mode_no_generated_filters_minified_files() {
        let project = fixture_project();
        let server = LoctreeServer::new();

        fs::write(
            project.path().join("src/banner.rs"),
            "pub fn banner_marker() {}\n",
        )
        .expect("write banner.rs");
        fs::write(
            project.path().join("src/mermaid.min.js"),
            "function banner_marker() {}\n",
        )
        .expect("write mermaid.min.js");

        let initial = server.context(Parameters(params_for(project.path()))).await;
        serde_json::from_str::<serde_json::Value>(&initial).expect("prime snapshot");

        // 1) Default (no_generated = false): both files matched
        let output_default = server
            .find(Parameters(FindParams {
                locations_only: false,
                full: true,
                preset: None,
                exclude_tests: false,
                with_aicx: false,
                aicx_project: None,
                project: project.path().display().to_string(),
                force_no_git: true,
                name: "banner_marker".to_string(),
                mode: "literal".to_string(),
                limit: None,
                lang: None,
                exported_only: false,
                dead_only: false,
                min_score: None,
                similar: None,
                file: None,
                whole_token: false,
                no_generated: false,
                group_by_file: false,
                count_only: false,
                offset: 0,
                query: None,
                files: None,
                expand_macros: false,
            }))
            .await;
        let val_default: serde_json::Value =
            serde_json::from_str(&output_default).expect("valid JSON");
        assert_eq!(val_default["total"], 2);

        // 2) Opt-in (no_generated = true): minified file filtered
        let output_filtered = server
            .find(Parameters(FindParams {
                locations_only: false,
                full: true,
                preset: None,
                exclude_tests: false,
                with_aicx: false,
                aicx_project: None,
                project: project.path().display().to_string(),
                force_no_git: true,
                name: "banner_marker".to_string(),
                mode: "literal".to_string(),
                limit: None,
                lang: None,
                exported_only: false,
                dead_only: false,
                min_score: None,
                similar: None,
                file: None,
                whole_token: false,
                no_generated: true,
                group_by_file: false,
                count_only: false,
                offset: 0,
                query: None,
                files: None,
                expand_macros: false,
            }))
            .await;
        let val_filtered: serde_json::Value =
            serde_json::from_str(&output_filtered).expect("valid JSON");
        assert_eq!(val_filtered["total"], 1);
        let occurrences = val_filtered["matches"]["occurrences"]
            .as_array()
            .expect("occurrences");
        assert_eq!(occurrences.len(), 1);
        assert_eq!(occurrences[0]["file"], "src/banner.rs");
        assert_eq!(val_filtered["matches"]["generated_skipped"], 1);
        let cov = val_filtered["matches"]["coverage_line"].as_str().unwrap();
        assert!(
            cov.contains("generated_skipped: 1"),
            "coverage line must include generated_skipped: 1, got {cov}"
        );
    }

    #[tokio::test]
    async fn follow_twins_exposes_classification_for_agent_action() {
        let project = fixture_project();
        let server = LoctreeServer::new();

        fs::write(
            project.path().join("src/left.rs"),
            r#"pub fn shared_marker(input: MarkerConfig) -> MarkerOutput {
    unimplemented!("{input:?}")
}"#,
        )
        .expect("write left twin");
        fs::write(
            project.path().join("src/right.rs"),
            r#"pub fn shared_marker(input: MarkerConfig) -> MarkerOutput {
    unimplemented!("{input:?}")
}"#,
        )
        .expect("write right twin");
        fs::write(
            project.path().join("src/lib.rs"),
            r#"pub mod foo;
pub mod left;
pub mod right;

pub fn public_entry() {
    foo::helper();
}"#,
        )
        .expect("rewrite lib.rs");

        let initial = server.context(Parameters(params_for(project.path()))).await;
        serde_json::from_str::<serde_json::Value>(&initial).expect("prime snapshot");

        let output = server
            .follow(Parameters(FollowParams {
                project: project.path().display().to_string(),
                force_no_git: true,
                scope: "twins".to_string(),
                handler: None,
                limit: None,
                class: None,
                offset: 0,
            }))
            .await;

        let value: serde_json::Value =
            serde_json::from_str(&output).expect("follow output should be valid JSON");
        let signals = value["trails"]["twins"]["signals"]
            .as_array()
            .expect("twins signals array");
        let marker = signals
            .iter()
            .find(|signal| signal["symbol"] == "shared_marker")
            .unwrap_or_else(|| panic!("shared_marker twin should be present: {output}"));

        assert_eq!(marker["classification"], "duplicate");
        assert_eq!(marker["action"], "consolidate into single module");
    }

    #[tokio::test]
    async fn follow_twins_includes_route_twins() {
        let project = fixture_project();
        let server = LoctreeServer::new();

        // Synthesize two Python files that both register POST /api/stt
        // with a FastAPI-shaped decorator. The detector only needs the
        // route surface to populate `FileAnalysis::routes`.
        fs::write(
            project.path().join("src/analyze_server.py"),
            r#"from fastapi import FastAPI
app = FastAPI()

@app.post("/api/stt")
def transcribe_voice():
    return {"ok": True}
"#,
        )
        .expect("write analyze_server.py");
        fs::write(
            project.path().join("src/review_server.py"),
            r#"from fastapi import FastAPI
app = FastAPI()

@app.post("/api/stt")
def transcribe_voice():
    return {"ok": False}
"#,
        )
        .expect("write review_server.py");

        let initial = server.context(Parameters(params_for(project.path()))).await;
        serde_json::from_str::<serde_json::Value>(&initial).expect("prime snapshot");

        let output = server
            .follow(Parameters(FollowParams {
                project: project.path().display().to_string(),
                force_no_git: true,
                scope: "twins".to_string(),
                handler: None,
                limit: None,
                class: None,
                offset: 0,
            }))
            .await;

        let value: serde_json::Value =
            serde_json::from_str(&output).expect("follow output should be valid JSON");

        // The route_twins envelope MUST exist (parity contract with CLI).
        let route_twins = value["trails"]["twins"]["route_twins"]
            .as_object()
            .unwrap_or_else(|| {
                panic!(
                    "MCP follow(twins) must expose route_twins envelope for CLI parity: {output}"
                )
            });
        let total = route_twins["total"].as_u64().unwrap_or(0);
        let signals = route_twins["signals"]
            .as_array()
            .expect("route_twins.signals array");

        // If the Python analyzer in this build surfaces FastAPI routes,
        // the duplicate POST /api/stt must show up; if it does not
        // surface routes at all (analyzer feature flag), the envelope
        // is still present (total=0) so the contract still holds.
        if total > 0 {
            let stt_collision = signals.iter().find(|sig| {
                sig["path"] == "/api/stt" && sig["method"].as_str().unwrap_or("") == "POST"
            });
            assert!(
                stt_collision.is_some(),
                "POST /api/stt must surface as a route twin when route analyzer is active: {output}"
            );
        }
    }

    #[tokio::test]
    async fn focus_summary_counts_external_edges_it_lists() {
        let project = fixture_project();
        let server = LoctreeServer::new();

        fs::create_dir_all(project.path().join("src/pages")).expect("create pages dir");
        fs::write(
            project.path().join("src/pages/mod.rs"),
            r#"use crate::foo::helper;

pub fn page() {
    let _ = helper();
}
"#,
        )
        .expect("write pages module");

        let output = server
            .focus(Parameters(FocusParams {
                project: project.path().display().to_string(),
                force_no_git: true,
                directory: "src/pages".to_string(),
                consumers: true,
                no_consumers: false,
                depth: None,
                rescan: false,
                expand_macros: false,
            }))
            .await;

        let value: serde_json::Value =
            serde_json::from_str(&output).expect("focus output should be valid JSON");
        let listed_deps = value["external_dependencies"]
            .as_array()
            .expect("external deps array")
            .len();

        assert!(
            listed_deps > 0,
            "fixture should produce at least one external dependency: {output}"
        );
        assert_eq!(
            value["summary"]["external_dependency_edges"], listed_deps,
            "summary should count the same external dependency edges focus lists"
        );
    }

    #[tokio::test]
    async fn context_format_defaults_to_json() {
        let project = fixture_project();
        let output = context_output(project.path(), |_| {}).await;
        let value: Value = serde_json::from_str(&output).expect("valid context json");

        assert_eq!(value["protocol"], "loctree.context_atlas.v1");
        assert!(value.get("markdown").is_none());
        assert_ne!(value["format"], "markdown");
    }

    #[tokio::test]
    async fn context_format_markdown_returns_pill() {
        let project = fixture_project();
        let output = context_output(project.path(), |params| {
            params.format = ContextFormat::Markdown;
        })
        .await;
        let value: Value = serde_json::from_str(&output).expect("valid markdown wrapper json");

        assert_eq!(value["protocol"], "loctree.context_atlas.v1");
        assert_eq!(value["format"], "markdown");
        assert_eq!(value["status"], "complete");
        assert!(
            value
                .pointer("/receipt/snapshot/fingerprint/value")
                .is_some()
        );
        assert!(
            value["markdown"]
                .as_str()
                .expect("markdown string")
                .starts_with("# Loctree Context")
        );
        // A small fixture fits in a single page: no truncation (forbidden by
        // decree), pagination is inert, and the receipt accounts for the full
        // pack so completeness is provable rather than trusted.
        assert_eq!(value["pagination"]["paginated"], serde_json::json!(false));
        assert!(value["pagination"]["next_section"].is_null());
        assert!(
            value.pointer("/receipt/full_context/sha256").is_some(),
            "receipt must check off full context via a whole-pack digest"
        );
        assert!(
            value["receipt"]["full_context"]["total_bytes"]
                .as_u64()
                .expect("full_context.total_bytes")
                > 0
        );
        assert_eq!(
            value["receipt"]["full_context"]["complete_in_this_response"],
            serde_json::json!(true)
        );
        // Truncation fields are gone — agents must never get a lossy head.
        assert!(value.get("truncated").is_none());
        assert!(value.get("read_cards_hint").is_none());
    }

    /// Parse explicit values without changing the process environment.
    #[test]
    fn context_markdown_budget_env_matrix() {
        assert_eq!(
            context_markdown_budget_from_value(None),
            CONTEXT_MARKDOWN_BUDGET_DEFAULT,
            "default applies when env var is unset"
        );

        assert_eq!(
            context_markdown_budget_from_value(Some("60000")),
            60_000,
            "valid override is honored"
        );

        assert_eq!(
            context_markdown_budget_from_value(Some("1500")),
            CONTEXT_MARKDOWN_BUDGET_DEFAULT,
            "sub-floor value is rejected and falls back to the default"
        );

        assert_eq!(
            context_markdown_budget_from_value(Some("0")),
            CONTEXT_MARKDOWN_BUDGET_DEFAULT,
            "zero is rejected and falls back to the default"
        );

        assert_eq!(
            context_markdown_budget_from_value(Some("not-a-number")),
            CONTEXT_MARKDOWN_BUDGET_DEFAULT,
            "non-numeric is rejected and falls back to the default"
        );
    }

    #[test]
    fn oversized_tool_response_writes_full_payload_artifact_and_marker() {
        let temp = tempfile::tempdir().expect("temp dir");
        let raw = serde_json::json!({
            "tool": "slice",
            "items": ["x".repeat(CONTEXT_MARKDOWN_BUDGET_DEFAULT + 8_000)]
        })
        .to_string();

        let response = budget_tool_response("slice", Some(temp.path()), raw.clone());
        assert!(
            response.chars().count() <= CONTEXT_MARKDOWN_BUDGET_DEFAULT,
            "budgeted response must stay under default budget"
        );

        let marker: Value = serde_json::from_str(&response).expect("marker JSON");
        assert_eq!(marker["protocol"], MCP_RESPONSE_BUDGET_PROTOCOL);
        assert_eq!(marker["tool"], "slice");
        assert_eq!(marker["status"], "truncated_for_mcp_token_budget");
        let artifact_path = marker["full_payload"]["path"]
            .as_str()
            .expect("full payload path");
        assert!(
            artifact_path.ends_with(".full.json"),
            "marker must point at concrete full JSON artifact: {artifact_path}"
        );
        assert!(
            artifact_path.contains("mcp-payloads"),
            "full payload must spill outside the repo: {artifact_path}"
        );
        assert!(
            !artifact_path.contains("mcp-response-payloads"),
            "legacy in-repo payload dir must not be used: {artifact_path}"
        );
        let artifact = fs::read_to_string(artifact_path).expect("read full payload artifact");
        assert_eq!(artifact, raw, "artifact must preserve unmodified payload");
    }

    #[test]
    fn oversized_prism_tool_response_writes_full_payload_artifact_and_marker() {
        let temp = tempfile::tempdir().expect("temp dir");
        let value = serde_json::json!({
            "tool": "prism",
            "items": ["x".repeat(CONTEXT_MARKDOWN_BUDGET_DEFAULT + 8_000)]
        });
        let pretty = serde_json::to_string_pretty(&value).expect("pretty payload");
        let response = tool_json_response("prism", Some(temp.path()), value);
        assert!(
            response.chars().count() <= CONTEXT_MARKDOWN_BUDGET_DEFAULT,
            "budgeted prism response must stay under default budget"
        );

        let marker: Value = serde_json::from_str(&response).expect("marker JSON");
        assert_eq!(marker["protocol"], MCP_RESPONSE_BUDGET_PROTOCOL);
        assert_eq!(marker["tool"], "prism");
        assert_eq!(marker["status"], "truncated_for_mcp_token_budget");
        let artifact_path = marker["full_payload"]["path"]
            .as_str()
            .expect("full payload path");
        assert!(
            artifact_path.ends_with(".full.json"),
            "marker must point at concrete full JSON artifact: {artifact_path}"
        );
        let artifact = fs::read_to_string(artifact_path).expect("read full payload artifact");
        assert_eq!(
            artifact, pretty,
            "prism artifact must preserve the pretty-printed payload"
        );
    }

    #[test]
    fn budgeted_tool_response_keeps_small_payload_unchanged() {
        let raw = serde_json::json!({ "ok": true, "items": [1, 2, 3] }).to_string();
        let response = budget_tool_response("tree", None, raw.clone());
        assert_eq!(response, raw);
    }

    fn synthetic_pack_markdown(section_count: usize, section_chars: usize) -> String {
        let mut out = String::from("# Loctree Context — synthetic\n\nlead-in line\n\n");
        for s in 0..section_count {
            out.push_str(&format!("## Section {s}\n\n"));
            out.push_str(&"x".repeat(section_chars));
            out.push('\n');
        }
        out
    }

    #[test]
    fn split_markdown_keeps_preamble_as_overview_and_counts_h2() {
        let md = synthetic_pack_markdown(2, 10);
        let sections = split_markdown_sections(&md);
        // Overview (title block) + 2 `## ` sections.
        assert_eq!(sections.len(), 3);
        assert_eq!(sections[0].title, "Overview");
        assert_eq!(sections[1].title, "Section 0");
        assert_eq!(sections[2].title, "Section 1");
        // `### ` must not start a new top-level section.
        let nested = "# Title\n\n## Top\n\n### Sub\n\nbody\n";
        let nested_sections = split_markdown_sections(nested);
        assert_eq!(
            nested_sections.len(),
            2,
            "### must stay inside its ## parent"
        );
    }

    #[test]
    fn paginate_returns_whole_pack_unchanged_when_it_fits() {
        let md = synthetic_pack_markdown(3, 50);
        let page = paginate_context_markdown(&md, None, 1_000_000);
        assert!(!page.paginated, "small pack must not paginate");
        assert_eq!(page.markdown, md, "whole pack returned byte-for-byte");
        assert!(page.next_section.is_none());
    }

    #[test]
    fn paginate_splits_and_stays_under_budget_when_oversized() {
        // 6 sections × ~2KB each ≈ 12KB; budget 3KB forces pagination.
        let md = synthetic_pack_markdown(6, 2_000);
        let budget = 3_000;
        let page = paginate_context_markdown(&md, None, budget);
        assert!(page.paginated, "oversized pack must paginate");
        assert!(
            page.markdown.len() <= budget,
            "page {} must fit budget {budget}",
            page.markdown.len()
        );
        assert!(page.next_section.is_some(), "more sections must remain");
        assert!(
            page.sections_emitted >= 1,
            "always emit at least one section"
        );
    }

    #[test]
    fn paginate_cursor_walks_every_section_exactly_once_in_order() {
        let md = synthetic_pack_markdown(6, 2_000);
        let budget = 3_000;
        let total = split_markdown_sections(&md).len();

        let mut cursor: Option<usize> = None;
        let mut covered: Vec<usize> = Vec::new();
        let mut guard = 0;
        loop {
            let page = paginate_context_markdown(&md, cursor, budget);
            assert_eq!(page.total_sections, total);
            for i in 0..page.sections_emitted {
                covered.push(page.section_start + i);
            }
            match page.next_section {
                Some(next) => {
                    assert!(next > page.section_start, "cursor must advance");
                    cursor = Some(next);
                }
                None => break,
            }
            guard += 1;
            assert!(guard < 100, "cursor walk must terminate");
        }
        let expected: Vec<usize> = (0..total).collect();
        assert_eq!(covered, expected, "every section read once, in order");
    }

    #[test]
    fn paginate_emits_single_oversized_section_intact() {
        let md = synthetic_pack_markdown(1, 20_000);
        let budget = 4_000;
        let page = paginate_context_markdown(&md, Some(1), budget);
        assert!(page.paginated);
        assert_eq!(page.sections_emitted, 1);
        assert!(
            page.markdown.len() >= 20_000,
            "oversized single section must be emitted intact, got {} bytes",
            page.markdown.len()
        );
        assert!(
            !page.markdown.contains("truncated:"),
            "section body must not be mid-section truncated"
        );
    }

    #[tokio::test]
    async fn context_markdown_response_carries_pagination_block() {
        let project = fixture_project();
        let output = context_output(project.path(), |params| {
            params.format = ContextFormat::Markdown;
        })
        .await;
        let value: Value = serde_json::from_str(&output).expect("valid markdown wrapper json");
        // The tiny fixture fits the budget, so this is a whole-pack response:
        // pagination present, not paginated, status complete.
        assert_eq!(value["format"], "markdown");
        assert_eq!(value["status"], "complete");
        assert_eq!(value["pagination"]["paginated"], false);
        assert!(value["pagination"]["next_section"].is_null());
        assert!(
            value["markdown"]
                .as_str()
                .expect("markdown string")
                .starts_with("# Loctree Context")
        );
    }

    #[test]
    fn context_format_rejects_unknown() {
        let payload = serde_json::json!({
            "project": ".",
            "force_no_git": true,
            "format": "xml"
        });

        assert!(serde_json::from_value::<ContextParams>(payload).is_err());
    }

    #[tokio::test]
    async fn context_rejects_non_git_project_without_force_flag() {
        let project = non_git_fixture_project();
        let server = LoctreeServer::new();
        let mut params = params_for(project.path());
        params.force_no_git = false;
        let output = server.context(Parameters(params)).await;
        let value: Value = serde_json::from_str(&output).expect("error should be json-safe");

        assert!(
            value["error"]
                .as_str()
                .unwrap()
                .contains("not inside a git repository")
        );
    }

    #[tokio::test]
    async fn context_accepts_non_git_project_with_force_flag() {
        let project = non_git_fixture_project();
        let server = LoctreeServer::new();
        let mut params = params_for(project.path());
        params.force_no_git = true;
        let output = server.context(Parameters(params)).await;
        let value: Value = serde_json::from_str(&output).expect("success should be json-safe");
        println!("Value: {:?}", value);

        // Should return a valid payload (not an error string)
        assert!(value.get("error").is_none());
        assert!(value.get("data").is_some() || value.get("atlas").is_some());
    }

    #[tokio::test]
    async fn context_no_scan_returns_json_error_without_snapshot() {
        let project = fixture_project();
        let output = context_output(project.path(), |params| {
            params.no_scan = true;
        })
        .await;
        let value: Value = serde_json::from_str(&output).expect("error should be json-safe");

        assert!(value["error"].as_str().unwrap().contains("no_scan=true"));
    }

    #[tokio::test]
    async fn older_generation_warns_on_no_scan_and_rebuilds_on_normal_load() {
        assert_incompatible_generation("loctree-structural-v1-older", "older").await;
    }

    #[tokio::test]
    async fn newer_generation_warns_on_no_scan_and_rebuilds_on_normal_load() {
        assert_incompatible_generation("loctree-structural-v999-newer", "newer").await;
    }

    async fn assert_incompatible_generation(generation: &str, direction: &str) {
        let project = fixture_project();
        let server = LoctreeServer::new();
        let mut snapshot = Snapshot::new(vec![project.path().display().to_string()]);
        snapshot.metadata.analysis_generation = generation.into();
        snapshot
            .save(project.path())
            .expect("persist incompatible facts");
        for format in [ContextFormat::Json, ContextFormat::Markdown] {
            let mut params = params_for(project.path());
            params.no_scan = true;
            params.no_aicx = true;
            params.format = format;
            let response: Value = serde_json::from_str(&server.context(Parameters(params)).await)
                .expect("response JSON");
            assert_eq!(response["receipt"]["snapshot"]["staleness"]["stale"], true);
            assert_eq!(
                response["receipt"]["snapshot"]["analysis_generation"],
                generation
            );
            let warning = response["receipt"]["warnings"][0]
                .as_str()
                .expect("warning");
            assert!(
                warning.contains(&format!("{direction} generation {generation}"))
                    && warning.contains("loct scan"),
                "{warning}"
            );
        }
        let mut params = params_for(project.path());
        params.no_scan = true;
        params.no_aicx = true;
        params.fail_stale = true;
        let refused: Value =
            serde_json::from_str(&server.context(Parameters(params)).await).expect("refusal JSON");
        let error = refused["error"].as_str().expect("error");
        assert!(
            error.contains("analysis generation") && error.contains("loct scan"),
            "{error}"
        );
        let fresh = server
            .get_snapshot(
                project.path(),
                SnapshotLoadOptions {
                    force_no_git: true,
                    ..Default::default()
                },
            )
            .await
            .expect("default upgrade");
        assert!(fresh.analysis_is_compatible());
        assert!(!fresh.files.is_empty());
    }

    #[test]
    fn mcp_server_does_not_shell_out_to_loctree_cli() {
        let source = include_str!("main.rs");
        let forbidden_process_bridges = [
            concat!("std::process", "::", "Command"),
            concat!("tokio::process", "::", "Command"),
            concat!("process", "::", "Command"),
            concat!("Command", "::", "new"),
            concat!("duct", "::", "cmd"),
            concat!("xshell", "::"),
            concat!("cargo", " run"),
        ];

        for needle in forbidden_process_bridges {
            assert!(
                !source.contains(needle),
                "loctree-mcp must use loctree library APIs instead of shelling out: found `{needle}`"
            );
        }
    }

    /// Guard against silently re-introducing path-traversal `nosemgrep`
    /// suppressions on the MCP project-path entrypoint. The real fix is
    /// `validate_project_path` — if a future change adds back a
    /// suppression to silence Semgrep instead of strengthening the
    /// validator, this test fails loudly. Test fixtures and unrelated
    /// suppressions inside this same file are still allowed; we only
    /// reject the specific tainted-path rule.
    #[test]
    fn mcp_project_path_has_no_tainted_path_suppressions() {
        let source = include_str!("main.rs");
        let needle = concat!("nose", "mgrep").to_string() + ": rust.actix.path-traversal";
        assert!(
            !source.contains(&needle),
            "loctree-mcp must validate project paths via `validate_project_path`, not suppress Semgrep: found `{needle}`"
        );
        let bare = concat!("// nose", "mgrep");
        let count = source.matches(bare).count();
        assert_eq!(
            count, 0,
            "loctree-mcp must not carry bare `nosemgrep` comments; rely on real validation instead"
        );
    }

    #[test]
    fn validate_project_path_rejects_empty_input() {
        let err = validate_project_path("", None).expect_err("empty input must reject");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn validate_project_path_rejects_whitespace_only_input() {
        let err = validate_project_path("   ", None).expect_err("whitespace input must reject");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn validate_project_path_rejects_null_bytes() {
        let err = validate_project_path("/tmp/proj\0/etc/passwd", None)
            .expect_err("NUL byte must reject");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn validate_project_path_rejects_parent_dir_segments() {
        let err = validate_project_path("../escape", None).expect_err("../escape must reject");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

        let err =
            validate_project_path("subdir/../../escape", None).expect_err("nested .. must reject");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn validate_project_path_accepts_relative_paths_without_traversal() {
        validate_project_path("subdir/file", None).expect("clean relative path must pass");
        validate_project_path("./subdir", None).expect("leading ./ must pass");
    }

    #[test]
    fn validate_project_path_with_allowlist_rejects_absolute_path_outside_root() {
        let temp = tempfile::tempdir().expect("temp dir");
        let allowed = vec![temp.path().to_path_buf()];
        // /etc is the canonical "out of bounds" target on Unix runners;
        // skipping the test cleanly on platforms where /etc cannot be
        // assumed keeps the suite hermetic.
        if Path::new("/etc").exists() {
            let err = validate_project_path("/etc", Some(&allowed))
                .expect_err("absolute path outside allowed root must reject");
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        }
    }

    #[test]
    fn validate_project_path_with_allowlist_accepts_absolute_path_inside_root() {
        let temp = tempfile::tempdir().expect("temp dir");
        // canonicalize so the prefix comparison matches /private/var/...
        // on macOS where /tmp -> /private/tmp.
        let allowed_canon = temp.path().canonicalize().expect("canonicalize temp");
        let inside = allowed_canon.join("inner");
        std::fs::create_dir_all(&inside).expect("mkdir inside");
        let allowed = vec![allowed_canon];
        validate_project_path(inside.to_str().expect("utf8"), Some(&allowed))
            .expect("absolute path inside allowed root must pass");
    }

    #[test]
    fn enforce_allowed_root_rejects_path_outside_allowlist() {
        let temp = tempfile::tempdir().expect("temp dir");
        let allowed_canon = temp.path().canonicalize().expect("canonicalize temp");
        let allowed = vec![allowed_canon];
        let outside = Path::new("/");
        let err = enforce_allowed_root(outside, Some(&allowed))
            .expect_err("post-canonical escape must reject");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn enforce_allowed_root_is_noop_when_unset() {
        // No allowlist configured -> any canonical path passes; this
        // preserves the local-trust behavior for operators
        // running the server locally without setting LOCTREE_MCP_ALLOWED_ROOTS.
        enforce_allowed_root(Path::new("/anywhere"), None)
            .expect("unset allowlist must be a no-op");
    }

    #[tokio::test]
    async fn resolve_existing_project_path_rejects_traversal() {
        let err = LoctreeServer::resolve_existing_project_path("../etc/passwd")
            .expect_err("traversal must reject");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("Invalid project path") || msg.contains(".."),
            "error message should explain the rejection, got: {msg}"
        );
    }

    #[tokio::test]
    async fn resolve_existing_project_path_rejects_null_byte() {
        let err = LoctreeServer::resolve_existing_project_path("/tmp/abc\0def")
            .expect_err("NUL byte must reject");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("Invalid project path") || msg.contains("NUL"),
            "error message should explain the rejection, got: {msg}"
        );
    }

    #[tokio::test]
    async fn resolve_existing_project_path_rejects_empty() {
        let err = LoctreeServer::resolve_existing_project_path("").expect_err("empty must reject");
        let msg = format!("{err:#}");
        assert!(msg.contains("Invalid project path"));
    }

    #[tokio::test]
    async fn context_tool_returns_model_readable_pretty_json() {
        let project = fixture_project();
        let output = context_output(project.path(), |_| {}).await;

        assert!(
            output.lines().count() > 1,
            "context output must not be one huge line"
        );
        assert!(
            output.contains("\n  \"protocol\""),
            "top-level JSON should be pretty-printed"
        );
        assert!(
            output.contains("\n    \"schema_version\""),
            "nested context data should be readable without char slicing"
        );
        serde_json::from_str::<serde_json::Value>(&output).expect("pretty output remains JSON");
    }

    #[tokio::test]
    async fn context_tool_respects_no_aicx() {
        let project = fixture_project();
        let output = context_output(project.path(), |params| {
            params.with_aicx = false;
            params.no_aicx = true;
        })
        .await;
        let response: serde_json::Value =
            serde_json::from_str(&output).expect("valid context response");

        assert!(response["data"]["memory"].is_null());
        assert_eq!(response["sections_skipped"], serde_json::json!(["memory"]));
    }

    #[tokio::test]
    async fn context_tool_with_file_param() {
        let project = fixture_project();
        let output = context_output(project.path(), |params| {
            params.file = Some("src/foo.rs".to_string());
        })
        .await;
        let response: serde_json::Value =
            serde_json::from_str(&output).expect("valid context response");

        assert_eq!(response["status"], "complete");
        assert!(response["data"].get("project").is_some());
        assert!(response["data"].get("structural").is_some());
    }

    #[tokio::test]
    async fn context_tool_materializes_context_atlas_pointer() {
        let project = fixture_project();
        let output = context_output(project.path(), |_| {}).await;
        let response: Value = serde_json::from_str(&output).expect("valid context response");

        assert_eq!(response["protocol"], "loctree.context_atlas.v1");
        assert_eq!(response["status"], "complete");
        assert!(response["atlas"].is_object());
        assert!(
            response["sections_loaded"]
                .as_array()
                .unwrap()
                .contains(&Value::String("receipt".to_string()))
        );
        assert!(
            response
                .pointer("/receipt/snapshot/fingerprint/value")
                .is_some()
        );
        assert!(response.pointer("/data/structural").is_some());
        assert!(response.pointer("/data/runtime").is_some());
    }

    #[tokio::test]
    async fn context_tool_returns_authority_labels() {
        let project = fixture_project();
        let output = context_output(project.path(), |params| {
            params.file = Some("src/foo.rs".to_string());
        })
        .await;
        let value: Value = serde_json::from_str(&output).expect("valid json");

        assert!(value.pointer("/data/authority/repo_verified").is_some());
        assert!(value.pointer("/data/authority/loctree_derived").is_some());
        assert!(value.pointer("/data/authority/semantic_guess").is_some());
    }

    #[tokio::test]
    async fn repo_view_exposes_snapshot_authority() {
        let project = fixture_project();
        let server = LoctreeServer::new();
        let output = server
            .repo_view(Parameters(ForAiParams {
                project: project.path().display().to_string(),
                force_no_git: true,
            }))
            .await;
        let value: Value = serde_json::from_str(&output).expect("valid repo-view json");

        assert!(value.pointer("/snapshot/fingerprint/value").is_some());
        assert!(value.pointer("/snapshot/git/commit").is_some());
        assert!(value.pointer("/snapshot/staleness/stale").is_some());
    }

    #[tokio::test]
    async fn repo_view_reports_atlas_available_when_receipt_matches_snapshot() {
        let project = fixture_project();
        let server = LoctreeServer::new();

        // Materialize atlas via context() — receipt.json mirrors the live snapshot.
        let _ = server.context(Parameters(params_for(project.path()))).await;

        let output = server
            .repo_view(Parameters(ForAiParams {
                project: project.path().display().to_string(),
                force_no_git: true,
            }))
            .await;
        let value: Value = serde_json::from_str(&output).expect("valid repo-view json");

        assert_eq!(
            value["context_atlas"]["status"],
            "atlas_available",
            "context_atlas payload: {}",
            serde_json::to_string_pretty(&value["context_atlas"]).unwrap_or_default()
        );
        assert_eq!(
            value["context_atlas"]["atlas_snapshot"], value["context_atlas"]["current_snapshot"],
            "fresh atlas must echo the live snapshot tag"
        );
    }

    #[tokio::test]
    async fn repo_view_reports_atlas_stale_when_receipt_mismatches_snapshot() {
        let project = fixture_project();
        let server = LoctreeServer::new();

        let _ = server.context(Parameters(params_for(project.path()))).await;
        let receipt_path = atlas_dir_for_project(project.path()).join("receipt.json");
        let raw = fs::read_to_string(&receipt_path).expect("read receipt");
        let mut receipt: Value = serde_json::from_str(&raw).expect("parse receipt");
        receipt["snapshot"] = Value::String("different-branch@deadbeef".to_string());
        fs::write(
            &receipt_path,
            serde_json::to_string_pretty(&receipt).expect("re-serialize receipt"),
        )
        .expect("write mutated receipt");

        let output = server
            .repo_view(Parameters(ForAiParams {
                project: project.path().display().to_string(),
                force_no_git: true,
            }))
            .await;
        let value: Value = serde_json::from_str(&output).expect("valid repo-view json");

        assert_eq!(value["context_atlas"]["status"], "atlas_stale");
        assert_eq!(
            value["context_atlas"]["atlas_snapshot"],
            "different-branch@deadbeef"
        );
        assert_ne!(
            value["context_atlas"]["atlas_snapshot"],
            value["context_atlas"]["current_snapshot"]
        );
        assert!(
            value["context_atlas"]["message"]
                .as_str()
                .unwrap_or("")
                .contains("misrepresent"),
            "stale atlas message must warn that cards no longer reflect the tree"
        );
    }

    #[tokio::test]
    async fn repo_view_reports_unknown_freshness_when_receipt_missing() {
        let project = fixture_project();
        let server = LoctreeServer::new();

        let _ = server.context(Parameters(params_for(project.path()))).await;
        let receipt_path = atlas_dir_for_project(project.path()).join("receipt.json");
        fs::remove_file(&receipt_path).expect("remove receipt");

        let output = server
            .repo_view(Parameters(ForAiParams {
                project: project.path().display().to_string(),
                force_no_git: true,
            }))
            .await;
        let value: Value = serde_json::from_str(&output).expect("valid repo-view json");

        assert_eq!(value["context_atlas"]["status"], "atlas_unknown_freshness");
        assert!(value["context_atlas"]["atlas_snapshot"].is_null());
    }

    #[tokio::test]
    async fn repo_view_matches_canonical_builder_for_cycles_twins_and_bounds() {
        let project = TempDir::new().expect("tempdir");
        let root = project.path();
        fs::write(
            root.join("strict_a.ts"),
            "import { strictB } from './strict_b';\nexport const strictA = () => strictB();\n",
        )
        .unwrap();
        fs::write(
            root.join("strict_b.ts"),
            "import { strictA } from './strict_a';\nexport const strictB = () => strictA();\n",
        )
        .unwrap();
        fs::write(
            root.join("lazy_a.py"),
            "def load_lazy_b() -> int:\n    from lazy_b import lazy_b\n    return lazy_b()\n\ndef lazy_a() -> int:\n    return 1\n",
        )
        .unwrap();
        fs::write(
            root.join("lazy_b.py"),
            "from lazy_a import lazy_a\n\ndef lazy_b() -> int:\n    return lazy_a() + 1\n",
        )
        .unwrap();
        fs::write(
            root.join("dup_one.ts"),
            "interface LocalCfg { count: number; }\nexport function dupHelper(input: LocalCfg): LocalCfg { return input; }\n",
        )
        .unwrap();
        fs::write(
            root.join("dup_two.ts"),
            "interface LocalCfg { count: number; }\nexport function dupHelper(input: LocalCfg): LocalCfg { return input; }\n",
        )
        .unwrap();
        fs::write(
            root.join("worker_one.py"),
            "def main(flag: bool) -> int:\n    return helper_a()\n\ndef helper_a() -> int:\n    return 1\n",
        )
        .unwrap();
        fs::write(
            root.join("worker_two.py"),
            "def main(flag: bool) -> int:\n    return helper_b()\n\ndef helper_b() -> int:\n    return 2\n",
        )
        .unwrap();
        let mut dead_src = String::new();
        for i in 0..14 {
            dead_src.push_str(&format!(
                "export function unusedExport{i:02}() {{ return {i}; }}\n"
            ));
        }
        fs::write(root.join("dead_pool.ts"), dead_src).unwrap();

        let server = LoctreeServer::new();
        let output = server
            .repo_view(Parameters(ForAiParams {
                project: root.display().to_string(),
                force_no_git: true,
            }))
            .await;
        assert!(
            output.len() < 8_192,
            "MCP repo-view output must remain bounded, got {} bytes",
            output.len()
        );
        let mcp_json: Value = serde_json::from_str(&output).expect("valid mcp repo-view json");

        let canonical_root = root.canonicalize().expect("canonical root");
        let snapshot = server
            .get_snapshot(
                &canonical_root,
                SnapshotLoadOptions {
                    force_no_git: true,
                    ..Default::default()
                },
            )
            .await
            .expect("cached snapshot");
        let lib_json =
            serde_json::to_value(build_repo_view(&snapshot, &canonical_root)).expect("lib json");

        assert_eq!(mcp_json["health"], lib_json["health"]);
        assert_eq!(mcp_json["summary"], lib_json["summary"]);
        assert_eq!(mcp_json["top_hubs"], lib_json["top_hubs"]);
        assert_eq!(mcp_json["quick_wins"], lib_json["quick_wins"]);
        assert_eq!(mcp_json["health"]["cycles"].as_u64(), Some(1));
        assert_eq!(mcp_json["health"]["lazy_cycles"].as_u64(), Some(1));
        assert_eq!(mcp_json["health"]["twins"].as_u64(), Some(1));
        assert_eq!(
            mcp_json["quick_wins"]["dead_to_remove"]
                .as_array()
                .expect("dead_to_remove")
                .len(),
            loctree::repo_view::REPO_VIEW_MAX_DEAD_TO_REMOVE
        );
    }

    #[test]
    fn public_mcp_tool_surface_is_limited_to_twelve_tools() {
        // The MCP surface stays intentionally bounded to the library-backed
        // agent workflow. `body` and `diff` close the consumer-parity gap;
        // report commands still belong in the `loct` CLI
        // (health/findings/audit/coverage). Adding a tool here remains a
        // surface-area decision; rename or update the assertion deliberately.
        //
        let source = include_str!("main.rs");
        let mut tools = Vec::new();
        let mut in_tool_attr = false;
        for line in source.lines() {
            let line = line.trim();
            if line == "#[tool(" {
                in_tool_attr = true;
                continue;
            }
            if !in_tool_attr {
                continue;
            }
            if let Some(rest) = line.strip_prefix("name = \"")
                && let Some((name, _)) = rest.split_once('"')
            {
                tools.push(name.to_string());
            }
            if line == ")]" {
                in_tool_attr = false;
            }
        }

        assert_eq!(
            tools,
            vec![
                "context",
                "repo-view",
                "slice",
                "body",
                "find",
                "impact",
                "diff",
                "tree",
                "focus",
                "follow",
                "suppressions",
                "prism",
            ]
        );
    }

    #[test]
    fn suppressions_mcp_tool_description_advertises_literal_matching() {
        let source = include_str!("main.rs");
        // Find the tool-description block for `name = "suppressions"`.
        let mut found = false;
        let mut description_line = String::new();
        let mut prev_is_tool_attr = false;
        let mut in_block = false;
        for line in source.lines() {
            let trimmed = line.trim();
            if trimmed == "#[tool(" {
                prev_is_tool_attr = true;
                in_block = false;
                continue;
            }
            if prev_is_tool_attr {
                if trimmed.starts_with("name = \"suppressions\"") {
                    in_block = true;
                }
                prev_is_tool_attr = false;
            }
            if in_block && trimmed.starts_with("description = \"") {
                description_line = trimmed.to_string();
                found = true;
                break;
            }
        }
        assert!(
            found,
            "suppressions tool description not found in main.rs — did it get renamed?"
        );
        let desc_lower = description_line.to_lowercase();
        assert!(
            desc_lower.contains("literal"),
            "suppressions tool description MUST advertise 'literal' detection \
             to describe how matches are selected. Found: {description_line}"
        );
        assert!(
            desc_lower.contains("does not classify suppressions by intent"),
            "Describe the limits of literal matching. Found: {description_line}"
        );
    }

    #[tokio::test]
    async fn context_parses_and_applies_scope_mode_and_aicx_project() {
        let project = fixture_project();
        fs::create_dir_all(project.path().join("src/mod_a")).expect("create mod_a");
        fs::create_dir_all(project.path().join("src/mod_b")).expect("create mod_b");
        fs::write(project.path().join("src/mod_a/a.rs"), "pub fn fn_a() {}\n").expect("write a.rs");
        fs::write(project.path().join("src/mod_b/b.rs"), "pub fn fn_b() {}\n").expect("write b.rs");

        let server = LoctreeServer::new();
        let params: ContextParams = serde_json::from_value(serde_json::json!({
            "project": project.path().display().to_string(),
            "force_no_git": true,
            "no_aicx": true,
            "scope": ["path:src/mod_a", "path:src/mod_b"],
            "scope_mode": "any",
            "aicx_project": "Vetcoders/custom-bucket"
        }))
        .expect("deserialize ContextParams with scope_mode and aicx_project");
        assert_eq!(params.scope_mode.as_deref(), Some("any"));
        assert_eq!(
            params.aicx_project.as_deref(),
            Some("Vetcoders/custom-bucket")
        );

        let output = server.context(Parameters(params)).await;
        let value: Value = serde_json::from_str(&output).expect("valid context json");
        let paths: Vec<&str> = value["data"]["structural"]["files"]
            .as_array()
            .expect("structural.files")
            .iter()
            .filter_map(|f| f["path"].as_str())
            .collect();
        assert!(
            paths.contains(&"src/mod_a/a.rs") && paths.contains(&"src/mod_b/b.rs"),
            "scope_mode=any should union disjoint path scopes, got: {paths:?}"
        );

        let bad_params: ContextParams = serde_json::from_value(serde_json::json!({
            "project": project.path().display().to_string(),
            "force_no_git": true,
            "no_aicx": true,
            "scope": ["path:src/mod_a"],
            "scope_mode": "invalid"
        }))
        .expect("deserialize ContextParams with invalid scope_mode");
        let err_output = server.context(Parameters(bad_params)).await;
        let err_val: Value = serde_json::from_str(&err_output).expect("error JSON");
        assert!(
            err_val["error"]
                .as_str()
                .unwrap_or_default()
                .contains("unknown --scope-mode 'invalid'"),
            "invalid scope_mode should fail loudly: {err_output}"
        );
    }

    #[tokio::test]
    async fn slice_no_consumers_and_focus_rescan_work_as_cli_parity() {
        let project = fixture_project();
        let server = LoctreeServer::new();

        // Prime initial snapshot
        let _ = server.context(Parameters(params_for(project.path()))).await;

        let slice_out = server
            .slice(Parameters(SliceParams {
                project: project.path().display().to_string(),
                force_no_git: true,
                file: Some("src/foo.rs".to_string()),
                consumers: true,
                no_consumers: true,
                depth: None,
                rescan: false,
                files: None,
                expand_macros: false,
            }))
            .await;
        let slice_val: Value = serde_json::from_str(&slice_out).expect("slice JSON");
        assert_eq!(slice_val["consumers_included"], false);
        assert!(
            slice_val["files"]
                .as_array()
                .expect("files")
                .iter()
                .all(|f| f["layer"] != "consumer"),
            "no_consumers=true must suppress consumer entries: {slice_out}"
        );

        // Create a brand new module directory after snapshot was primed
        fs::create_dir_all(project.path().join("src/fresh_mod")).expect("create fresh_mod");
        fs::write(
            project.path().join("src/fresh_mod/item.rs"),
            "pub fn fresh_fn() {}\n",
        )
        .expect("write fresh item.rs");

        let focus_out = server
            .focus(Parameters(FocusParams {
                project: project.path().display().to_string(),
                force_no_git: true,
                directory: "src/fresh_mod".to_string(),
                consumers: true,
                no_consumers: false,
                depth: None,
                rescan: true,
                expand_macros: false,
            }))
            .await;
        let focus_val: Value = serde_json::from_str(&focus_out).expect("focus JSON");
        assert_eq!(focus_val["rescan"], true);
        assert_eq!(focus_val["summary"]["files"], 1);
    }

    #[tokio::test]
    async fn focus_find_and_follow_default_unlimited_and_honor_explicit_limit() {
        let project = fixture_project();
        fs::create_dir_all(project.path().join("src/deps")).expect("create deps");
        fs::create_dir_all(project.path().join("src/hub")).expect("create hub");

        let mut hub_src = String::new();
        for idx in 0..24 {
            let file_name = format!("src/deps/d{idx}.ts");
            fs::write(
                project.path().join(&file_name),
                format!("export const dep_{idx} = {idx};\n"),
            )
            .expect("write dep");
            hub_src.push_str(&format!("import {{ dep_{idx} }} from '../deps/d{idx}';\n"));
        }
        // Generate > 55 literal occurrences of `dup_item` and > 15 dead exports
        for idx in 0..60 {
            hub_src.push_str(&format!("export const dead_{idx} = dup_item_{idx};\n"));
            hub_src.push_str("const _use_dup = dup_item;\n");
        }
        hub_src.push_str("export const dup_item = 1;\n");
        fs::write(project.path().join("src/hub/index.ts"), &hub_src).expect("write hub");

        let server = LoctreeServer::new();
        let _ = server.context(Parameters(params_for(project.path()))).await;

        // 1) focus emits all 24 external_dependencies without a 20-item chop
        let focus_out = server
            .focus(Parameters(FocusParams {
                project: project.path().display().to_string(),
                force_no_git: true,
                directory: "src/hub".to_string(),
                consumers: true,
                no_consumers: false,
                depth: None,
                rescan: false,
                expand_macros: false,
            }))
            .await;
        let focus_val: Value = serde_json::from_str(&focus_out).expect("focus JSON");
        assert_eq!(
            focus_val["external_dependencies"]
                .as_array()
                .expect("external_dependencies")
                .len(),
            24
        );

        // 2a) the default broad search is a preview: the complete count, a hard
        // cap of 20 lines and an explicit truncation flag. It must never pass
        // for the full 61-hit result.
        let find_default: FindParams = serde_json::from_value(serde_json::json!({
            "project": project.path().display().to_string(),
            "force_no_git": true,
            "name": "dup_item",
            "mode": "literal"
        }))
        .expect("deserialize FindParams without limit or full");
        assert!(find_default.limit.is_none() && !find_default.full);
        let preview_out = server.find(Parameters(find_default)).await;
        let preview: Value = serde_json::from_str(&preview_out).expect("find preview JSON");
        assert_eq!(preview["complete"], false, "{preview_out}");
        assert_eq!(preview["total"], 61, "{preview_out}");
        assert_eq!(
            preview["hint"], "Next: offset=20 (limit=1 for one hit)",
            "{preview_out}"
        );
        assert_eq!(preview["truncated"], true, "{preview_out}");
        assert_eq!(
            preview["lines"].as_array().map(Vec::len),
            Some(20),
            "{preview_out}"
        );
        assert!(
            preview.get("occurrences").is_none(),
            "a preview must not carry the detailed rows: {preview_out}"
        );
        assert_eq!(preview["files_matched"], 1, "{preview_out}");
        assert!(preview["scope"]["files_scanned"].as_u64().unwrap() > 0);

        // 2b) full=true emits all 61 literal occurrences (>50)
        let find_unbounded: FindParams = serde_json::from_value(serde_json::json!({
            "project": project.path().display().to_string(),
            "force_no_git": true,
            "name": "dup_item",
            "mode": "literal",
            "full": true
        }))
        .expect("deserialize FindParams with full=true");
        assert!(find_unbounded.limit.is_none());
        let find_out = server.find(Parameters(find_unbounded)).await;
        let find_val_raw: Value = serde_json::from_str(&find_out).expect("find JSON");
        let find_val = if let Some(path) = find_val_raw
            .pointer("/full_payload/path")
            .and_then(|v| v.as_str())
        {
            serde_json::from_str::<Value>(
                &fs::read_to_string(path).expect("read spilled find payload"),
            )
            .expect("parse spilled find payload")
        } else {
            find_val_raw
        };
        assert_eq!(find_val["matches"]["total"], 61);
        assert!(
            find_val["matches"]["coverage_line"]
                .as_str()
                .unwrap()
                .contains("scanned")
        );
        assert_eq!(find_val["matches"]["scope"], preview["scope"]);
        assert_eq!(
            find_val["matches"]["occurrences"]
                .as_array()
                .expect("occurrences")
                .len(),
            61
        );
        assert_eq!(find_val["matches"]["truncated"], false);

        // Explicit limit still caps
        let find_capped: FindParams = serde_json::from_value(serde_json::json!({
            "project": project.path().display().to_string(),
            "force_no_git": true,
            "name": "dup_item",
            "mode": "literal",
            "limit": 5, "full": true
        }))
        .expect("deserialize FindParams with explicit limit");
        let find_cap_out = server.find(Parameters(find_capped)).await;
        let find_cap_val: Value = serde_json::from_str(&find_cap_out).expect("find capped JSON");
        assert_eq!(
            find_cap_val["matches"]["occurrences"]
                .as_array()
                .expect("occurrences")
                .len(),
            5
        );
        assert_eq!(find_cap_val["matches"]["truncated"], true);

        // 3) follow without `limit` emits >10 dead signals, whereas explicit limit=3 caps at 3
        let follow_unbounded: FollowParams = serde_json::from_value(serde_json::json!({
            "project": project.path().display().to_string(),
            "force_no_git": true,
            "scope": "dead"
        }))
        .expect("deserialize FollowParams without limit");
        assert!(follow_unbounded.limit.is_none());
        let follow_out = server.follow(Parameters(follow_unbounded)).await;
        let follow_val: Value = serde_json::from_str(&follow_out).expect("follow JSON");
        let shown = follow_val["trails"]["dead_exports"]["shown"]
            .as_u64()
            .expect("shown");
        let total = follow_val["trails"]["dead_exports"]["total"]
            .as_u64()
            .expect("total");
        assert_eq!(shown, total);
        assert!(
            shown > 10,
            "expected >10 dead exports without limit, got {shown}"
        );

        let follow_capped: FollowParams = serde_json::from_value(serde_json::json!({
            "project": project.path().display().to_string(),
            "force_no_git": true,
            "scope": "dead",
            "limit": 3
        }))
        .expect("deserialize FollowParams with limit=3");
        let follow_cap_out = server.follow(Parameters(follow_capped)).await;
        let follow_cap_val: Value = serde_json::from_str(&follow_cap_out).expect("follow cap JSON");
        assert_eq!(follow_cap_val["trails"]["dead_exports"]["shown"], 3);
    }

    #[tokio::test]
    async fn find_occurrences_alias_reads_tracked_config_and_marks_more() {
        // `mode: "occurrences"` is the CLI spelling of the literal scan and must
        // read the same universe as the CLI: snapshot files PLUS tracked
        // non-AST config/infra text (`*.conf`, ...). Two hits with `limit: 1`
        // also pin the explicit `+N more` budget marker.
        let project = fixture_project();
        let server = LoctreeServer::new();
        fs::create_dir_all(project.path().join("nginx")).expect("create nginx dir");
        fs::write(
            project.path().join("nginx/site.conf"),
            "server {\n    proxy_pass http://127.0.0.1:8088;\n    proxy_pass http://127.0.0.1:8089;\n}\n",
        )
        .expect("write nginx conf");

        let request = serde_json::json!({
            "project": project.path().display().to_string(),
            "force_no_git": true,
            "name": "proxy_pass",
            "mode": "occurrences",
            "full": true, "limit": 1,
        });
        let params = serde_json::from_value::<FindParams>(request).expect("find params");
        let output = server.find(Parameters(params)).await;
        let value: serde_json::Value =
            serde_json::from_str(&output).expect("occurrences output should be JSON");

        assert_eq!(
            value["mode"], "literal",
            "alias resolves to literal: {output}"
        );
        assert_eq!(value["total"], 2, "both config hits are counted: {output}");
        let occurrences = value["matches"]["occurrences"]
            .as_array()
            .expect("occurrences array");
        assert_eq!(occurrences.len(), 1, "limit 1 pages the list: {output}");
        assert_eq!(occurrences[0]["file"], "nginx/site.conf", "{output}");
        assert_eq!(occurrences[0]["line"], 2, "{output}");
        assert_eq!(
            value["more"], "+1 more",
            "explicit truncation marker: {output}"
        );
    }

    #[tokio::test]
    async fn shared_cache_reused_across_server_instances() {
        let project = fixture_project();
        let shared_cache = Arc::new(RwLock::new(SnapshotCache::new(4)));
        let server_a = LoctreeServer::with_shared_cache(Arc::clone(&shared_cache));
        let server_b = LoctreeServer::with_shared_cache(Arc::clone(&shared_cache));
        let options = SnapshotLoadOptions {
            force_no_git: true,
            ..Default::default()
        };

        let snap_a = server_a
            .get_snapshot(project.path(), options)
            .await
            .expect("first server loads snapshot");
        let snap_b = server_b
            .get_snapshot(project.path(), options)
            .await
            .expect("second server reuses shared snapshot");

        assert!(
            Arc::ptr_eq(&snap_a.snapshot, &snap_b.snapshot),
            "second LoctreeServer sharing cache must reuse the exact Arc<Snapshot> without reloading"
        );
        let cache = shared_cache.read().await;
        assert_eq!(cache.entries.len(), 1);
    }

    #[tokio::test]
    async fn overlapping_requests_share_a_graph_without_lru_retention() {
        let project = fixture_project();
        let server = LoctreeServer::with_cache_capacity(0);
        let options = SnapshotLoadOptions {
            force_no_git: true,
            ..Default::default()
        };
        let (first, second) = tokio::join!(
            server.get_snapshot(project.path(), options),
            server.get_snapshot(project.path(), options),
        );
        let first = first.expect("first request");
        let second = second.expect("waiting request");
        assert!(Arc::ptr_eq(&first, &second));
        let later = server
            .get_snapshot(project.path(), options)
            .await
            .expect("request while previous answers are still using the graph");
        assert!(Arc::ptr_eq(&first, &later));
        let cache = server.cache.read().await;
        assert!(cache.entries.is_empty());
        // Answers that still hold the graph do not keep other projects waiting.
        assert_eq!(cache.slots.available_permits(), ACTIVE_SNAPSHOT_LIMIT);
    }

    #[tokio::test]
    async fn idle_watchdog_waits_while_in_flight_request_guard_is_active() {
        let guard = InFlightRequestGuard::enter();
        let watchdog = tokio::spawn(run_idle_watchdog(Duration::from_millis(80)));

        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            !watchdog.is_finished(),
            "idle watchdog must not terminate while a request is in flight"
        );

        drop(guard);
        // The in-flight counter is shared by the whole process, so parallel
        // tests can keep the watchdog waiting after this guard is released.
        tokio::time::timeout(Duration::from_secs(60), watchdog)
            .await
            .expect("idle watchdog should finish after in-flight request completes")
            .expect("watchdog task should succeed");
    }

    #[tokio::test]
    async fn find_symbols_mode_returns_bounded_definitions_roles_and_caller_count() {
        let project = fixture_project();
        let long_body_lines: String = (0..40)
            .map(|i| format!("    let step_{i} = {i};"))
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(
            project.path().join("src/foo.rs"),
            format!("pub fn helper() -> usize {{\n{long_body_lines}\n    42\n}}\n"),
        )
        .expect("write long foo.rs");

        let server = LoctreeServer::new();
        let initial = server.context(Parameters(params_for(project.path()))).await;
        serde_json::from_str::<serde_json::Value>(&initial).expect("prime snapshot");

        let request = serde_json::json!({
            "project": project.path().display().to_string(),
            "force_no_git": true,
            "name": "helper",
            "full": true,
        });
        let params = serde_json::from_value::<FindParams>(request).expect("find params");
        let output = server.find(Parameters(params)).await;
        let value: serde_json::Value = serde_json::from_str(&output).expect("find symbols JSON");

        // Backward-compatible fields remain present.
        assert!(value["symbol_matches"]["matches"].is_array(), "{output}");
        assert!(value["param_matches"]["matches"].is_array(), "{output}");
        assert!(value["semantic_matches"]["matches"].is_array(), "{output}");
        assert!(value["cross_matches"]["matches"].is_array(), "{output}");
        assert!(value["dead_status"].is_object(), "{output}");

        // Enriched definitions with bounded preview.
        let definitions = value["definitions"].as_array().expect("definitions array");
        assert_eq!(definitions.len(), 1, "{output}");
        let def = &definitions[0];
        assert_eq!(def["file"], "src/foo.rs", "{output}");
        assert_eq!(def["line"], 1, "{output}");
        assert_eq!(def["symbol"], "helper", "{output}");
        assert_eq!(def["truncated"], true, "{output}");
        let source_lines = def["source"].as_str().expect("source").lines().count();
        assert!(
            source_lines <= FIND_DEFINITION_LINE_CAP,
            "definition preview must be capped at {FIND_DEFINITION_LINE_CAP} lines, got {source_lines}"
        );

        // Concise roles / caller_count / files_matched summary.
        assert!(
            value["roles"]["definitions"].as_u64().unwrap_or(0) >= 1,
            "{output}"
        );
        assert!(value["roles"]["usages"].is_u64(), "{output}");
        assert_eq!(value["caller_count"], value["roles"]["usages"], "{output}");
        assert!(
            value["files_matched"].as_u64().unwrap_or(0) >= 2,
            "{output}"
        );
    }

    #[tokio::test]
    async fn find_missing_name_or_preset_lists_valid_parameters() {
        let project = fixture_project();
        let server = LoctreeServer::new();
        let request = serde_json::json!({
            "project": project.path().display().to_string(),
            "force_no_git": true,
        });
        let params = serde_json::from_value::<FindParams>(request).expect("find params");
        let output = server.find(Parameters(params)).await;
        let value: serde_json::Value = serde_json::from_str(&output).expect("error JSON");
        let err = value["error"].as_str().expect("error string");
        for param in ["name", "preset", "mode", "file", "project", "query"] {
            assert!(
                err.contains(param),
                "error message must mention valid parameter '{param}': {err}"
            );
        }
    }
}
