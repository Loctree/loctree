//! Global options shared across all CLI commands.
//!
//! 𝚅𝚒𝚋𝚎𝚌𝚛𝚊𝚏𝚝𝚎𝚍. with AI Agents by Vetcoders (c)2024-2026 LibraxisAI

use std::path::PathBuf;

use crate::types::ColorMode;

/// Global options that apply to all commands.
///
/// These flags can be used with any command and control output format,
/// verbosity, and other cross-cutting concerns.
#[derive(Debug, Clone, Default)]
pub struct GlobalOptions {
    /// Output as JSON (stdout is JSON only, warnings go to stderr)
    pub json: bool,

    /// Suppress all non-essential output including deprecation warnings
    pub quiet: bool,

    /// Color mode for terminal output
    pub color: ColorMode,

    /// Verbose output with progress information
    pub verbose: bool,

    /// Library/framework mode (tunes dead-code heuristics, ignores examples)
    pub library_mode: bool,

    /// Python library mode (treat __all__ exports as public API, skip dunder methods)
    pub python_library: bool,

    /// Additional Python package roots for import resolution
    pub py_roots: Vec<PathBuf>,

    /// Force fresh scan even if snapshot exists (--fresh)
    pub fresh: bool,

    /// Fail if no snapshot exists instead of auto-scanning (--no-scan)
    pub no_scan: bool,

    /// Serve the existing snapshot immediately, even when stale, and never
    /// scan (--no-rescan). A missing snapshot is an error; staleness is
    /// reported on stderr.
    pub no_rescan: bool,

    /// Fail if snapshot is stale (different git HEAD) - for CI (--fail-stale)
    pub fail_stale: bool,

    /// Override `.loctignore`: include normally-excluded files (tests, scripts,
    /// docs, ...) in this single read and mark them `ignored` in the output
    /// (--include-ignored). Uses an ephemeral scan; the persisted snapshot and
    /// all default commands stay unaffected. Does not override `.gitignore`.
    pub include_ignored: bool,

    /// Explicit opt-in to scan a directory that is not a git checkout
    /// (`--force-non-git-repository-snapshot` / `--force-non-git`).
    /// Default is refuse. Filesystem root `/` is still refused even with this
    /// flag. Pair of `LOCT_ALLOW_NON_GIT_ROOT` for tests.
    pub force_non_git: bool,
}
