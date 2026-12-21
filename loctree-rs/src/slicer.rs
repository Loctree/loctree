//! VS2 Holographic Slice - Extract context for AI agents
//!
//! The slicer extracts a 3-layer context for a target file:
//! - Core: The target file itself (full source code)
//! - Deps: Files imported by target (signatures only by default)
//! - Consumers: Files that import target (shown by default; hide with --no-consumers)
//!
//! This implements the "scan once, slice many" philosophy for AI-oriented analysis.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::args::ParsedArgs;
use crate::snapshot::Snapshot;
use crate::types::{FileAnalysis, ReexportKind};

fn assemble_slice_target_path(input: &str) -> io::Result<PathBuf> {
    if input.trim().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "slice target path is empty",
        ));
    }
    if input.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "slice target path contains NUL byte",
        ));
    }

    let mut out = PathBuf::new();
    let mut saw_any = false;
    for raw in input.split(['/', std::path::MAIN_SEPARATOR]) {
        if raw.is_empty() {
            if !saw_any {
                out.push(std::path::MAIN_SEPARATOR_STR);
                saw_any = true;
            }
            continue;
        }
        if raw == "." {
            continue;
        }
        if raw == ".." {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "slice target path contains '..' component",
            ));
        }
        out.push(raw);
        saw_any = true;
    }
    if !saw_any {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "slice target path is empty after sanitization",
        ));
    }
    Ok(out)
}

/// Configuration for slice operation
pub struct SliceConfig {
    /// Include consumer layer (files that import target)
    pub include_consumers: bool,
    /// Maximum depth for dependency traversal (default: 2).
    /// `0` keeps the target file only; consumers are still included when
    /// [`Self::include_consumers`] is set.
    pub max_depth: usize,
    /// When false (the default), core symbols are exported definitions only.
    /// `--include-locals` / `true` restores local symbol rows.
    pub include_locals: bool,
}

impl Default for SliceConfig {
    fn default() -> Self {
        Self {
            include_consumers: true,
            max_depth: 2,
            include_locals: false,
        }
    }
}

/// A file in the slice with its layer info
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SliceFile {
    /// File path relative to project root
    pub path: String,
    /// Layer: core, deps, or consumers
    pub layer: String,
    /// Lines of code
    pub loc: usize,
    /// Language (rust, typescript, etc.)
    pub language: String,
    /// File kind (code, test, config, doc, workflow, locale, resource, etc.)
    #[serde(default)]
    pub kind: String,
    /// Non-code resource membership, when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_kind: Option<String>,
    /// Depth from target (0 = core, 1 = direct dep, etc.)
    pub depth: usize,
    /// True when this file is normally excluded by `.loctignore` and is only
    /// visible because the read was run with `--include-ignored`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ignored: bool,
}

/// Symbol defined in the core layer of a slice/focus response.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CoreSymbol {
    /// Symbol name as indexed by Loctree.
    pub name: String,
    /// Symbol kind (function, struct, class, const, etc.).
    pub kind: String,
    /// Defining file, repo-relative.
    pub file: String,
    /// 1-based line number when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    /// True for exported symbols.
    #[serde(default)]
    pub exported: bool,
    /// Data provenance for this symbol row.
    pub authority: String,
}

/// Concrete follow-up command suggested by a slice/focus response.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SuggestedNext {
    pub command: String,
    pub reason: String,
}

impl SliceFile {
    pub(crate) fn from_analysis(
        file: &crate::types::FileAnalysis,
        layer: &str,
        depth: usize,
    ) -> Self {
        Self {
            path: file.path.clone(),
            layer: layer.to_string(),
            loc: file.loc,
            language: file.language.clone(),
            kind: file.kind.clone(),
            resource_kind: file.resource_kind.clone(),
            depth,
            ignored: file.ignored,
        }
    }

    pub(crate) fn descriptor(&self) -> String {
        match &self.resource_kind {
            Some(resource) => format!("{}, {}", self.language, resource),
            None if !self.kind.is_empty() && self.kind != "code" => {
                format!("{}, {}", self.language, self.kind)
            }
            _ => self.language.clone(),
        }
    }

    /// Human-output suffix marking a file that is normally hidden by
    /// `.loctignore` and only surfaced via `--include-ignored`.
    pub(crate) fn ignored_tag(&self) -> &'static str {
        if self.ignored {
            " [ignored: .loctignore]"
        } else {
            ""
        }
    }
}

/// The complete slice result
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HolographicSlice {
    /// Target file that was sliced
    pub target: String,
    /// Core layer files (the target itself)
    pub core: Vec<SliceFile>,
    /// Dependencies layer files
    pub deps: Vec<SliceFile>,
    /// Consumer layer files (who imports target)
    pub consumers: Vec<SliceFile>,
    /// Evidence and limits of consumer modeling, not a count of missing callers.
    #[serde(default)]
    pub consumer_coverage: ConsumerCoverage,
    /// Files that use symbols defined in the target without importing it —
    /// the symbol-graph consumer layer (Wave C-1). Catches the Swift
    /// intra-module case where the import graph is structurally silent.
    /// Heuristic confidence: name+scope resolution, not compiler truth.
    #[serde(default)]
    pub symbol_consumers: Vec<SymbolConsumer>,
    /// Symbols defined in the core file, with file:line provenance.
    #[serde(default)]
    pub core_symbols: Vec<CoreSymbol>,
    /// Provenance labels represented in this response.
    #[serde(default)]
    pub authority_labels: Vec<String>,
    /// Concrete next Loctree commands an agent can run from this slice.
    #[serde(default)]
    pub suggested_next: Vec<SuggestedNext>,
    /// Command bridges involving the target
    pub command_bridges: Vec<String>,
    /// Event bridges involving the target
    pub event_bridges: Vec<String>,
    /// Statistics
    pub stats: SliceStats,
}

/// One symbol-graph consumer of the slice target.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SymbolConsumer {
    /// Consumer file path relative to project root.
    pub path: String,
    /// Lines of code in the consumer, when the file is in the snapshot.
    #[serde(default)]
    pub loc: usize,
    /// Consumer language, when the file is in the snapshot.
    #[serde(default)]
    pub language: String,
    /// Target-defined symbol names this consumer touches.
    pub symbols: Vec<String>,
}

/// Coverage of represented consumer relationships, never compiler-complete usage.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsumerCoverage {
    pub status: ConsumerCoverageStatus,
    pub compiler_complete: bool,
    /// Denominator for snapshot-global unresolved re-export observations.
    pub snapshot_reexports: usize,
    /// Distinct resolved facades visited, excluding the target.
    pub reachable_barrels: usize,
    /// Counts are observations of the stated reason/scope, not missing consumers.
    pub diagnostics: Vec<ConsumerDiagnostic>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConsumerCoverageStatus {
    /// Old serialized results or projections that did not measure coverage.
    #[default]
    NotMeasured,
    NotRequested,
    /// No target-reachable qualification observed within the binding model.
    Modeled,
    Partial,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConsumerDiagnosticScope {
    /// Target or reachable facade observations; not proof of missing target usage.
    TargetReachable,
    /// Entire snapshot; target relevance has not been established.
    SnapshotGlobal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConsumerDiagnosticReason {
    UnresolvedReexports,
    MissingBindingMetadata,
    UnmodeledStarExports,
    WildcardReexports,
    NamespaceImports,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsumerDiagnostic {
    pub scope: ConsumerDiagnosticScope,
    pub reason: ConsumerDiagnosticReason,
    pub count: usize,
    pub message: String,
}

impl ConsumerCoverage {
    fn observe(
        &mut self,
        scope: ConsumerDiagnosticScope,
        reason: ConsumerDiagnosticReason,
        count: usize,
        message: &str,
    ) {
        if count == 0 {
            return;
        }
        if scope == ConsumerDiagnosticScope::TargetReachable {
            self.status = ConsumerCoverageStatus::Partial;
        }
        self.diagnostics.push(ConsumerDiagnostic {
            scope,
            reason,
            count,
            message: message.to_string(),
        });
    }

    /// Useful for human projections; machine projections retain the typed data.
    pub fn notes(&self) -> Vec<String> {
        self.diagnostics.iter().map(Self::format_note).collect()
    }

    /// Notes of one scope. A structured report prints snapshot-global notes
    /// once and target-reachable notes on the file they belong to.
    pub fn notes_for(&self, scope: ConsumerDiagnosticScope) -> Vec<String> {
        self.diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.scope == scope)
            .map(Self::format_note)
            .collect()
    }

    fn format_note(diagnostic: &ConsumerDiagnostic) -> String {
        let scope = match diagnostic.scope {
            ConsumerDiagnosticScope::TargetReachable => "target-reachable",
            ConsumerDiagnosticScope::SnapshotGlobal => "snapshot-global, target relevance unknown",
        };
        format!(
            "Consumer coverage ({scope}, {} observations): {}",
            diagnostic.count, diagnostic.message
        )
    }
}

pub(crate) fn collect_core_symbols(file: &FileAnalysis, include_locals: bool) -> Vec<CoreSymbol> {
    let mut symbols = Vec::new();
    for export in &file.exports {
        symbols.push(CoreSymbol {
            name: export.name.clone(),
            kind: export.kind.clone(),
            file: file.path.clone(),
            line: export.line,
            exported: true,
            authority: "LoctreeDerived".to_string(),
        });
    }
    if include_locals {
        for local in &file.local_symbols {
            symbols.push(CoreSymbol {
                name: local.name.clone(),
                kind: local.kind.clone(),
                file: file.path.clone(),
                line: local.line,
                exported: local.is_exported,
                authority: "LoctreeDerived".to_string(),
            });
        }
    }
    symbols.sort_by(|a, b| {
        a.file
            .cmp(&b.file)
            .then(a.line.cmp(&b.line))
            .then(a.name.cmp(&b.name))
    });
    symbols
}

pub(crate) fn authority_labels(has_semantic_guess: bool) -> Vec<String> {
    let mut labels = vec!["RepoVerified".to_string(), "LoctreeDerived".to_string()];
    if has_semantic_guess {
        labels.push("SemanticGuess".to_string());
    }
    labels
}

pub(crate) fn suggested_next_for_symbols(
    target_command: String,
    symbols: &[CoreSymbol],
) -> Vec<SuggestedNext> {
    let mut steps = Vec::new();
    // Suggest exported hubs only. A `mod` declaration is a route to another
    // file, not a body to read, and a local is not the surface an agent
    // should open first.
    let mut seen_names = std::collections::HashSet::new();
    for symbol in symbols {
        if !symbol.exported || symbol.kind == "module" {
            continue;
        }
        if !seen_names.insert(symbol.name.clone()) {
            continue;
        }
        let quoted = shell_quote(&symbol.name);
        steps.push(SuggestedNext {
            command: format!("loct occurrences {quoted} --json"),
            reason: format!("verify literal/reference sites for {}", symbol.name),
        });
        steps.push(SuggestedNext {
            command: format!("loct body {quoted} --json"),
            reason: format!("inspect the defining body for {}", symbol.name),
        });
    }
    steps.push(SuggestedNext {
        command: target_command,
        reason: "inspect blast radius before modifying this surface".to_string(),
    });
    let mut seen_commands = std::collections::HashSet::new();
    steps.retain(|step| seen_commands.insert(step.command.clone()));
    steps
}

/// Human lines for a multi-file report.
///
/// Snapshot-global diagnostics are identical for every file in one snapshot,
/// so they are emitted once. Target-reachable diagnostics stay attached to
/// the file they describe.
pub fn structured_coverage_lines<'a>(
    items: impl IntoIterator<Item = (&'a str, &'a ConsumerCoverage)>,
) -> Vec<String> {
    let items: Vec<_> = items.into_iter().collect();
    let mut lines = Vec::new();
    let mut seen_global = std::collections::HashSet::new();
    for (_, coverage) in &items {
        for note in coverage.notes_for(ConsumerDiagnosticScope::SnapshotGlobal) {
            if seen_global.insert(note.clone()) {
                lines.push(note);
            }
        }
    }
    for (target, coverage) in &items {
        for note in coverage.notes_for(ConsumerDiagnosticScope::TargetReachable) {
            lines.push(format!("`{target}`: {note}"));
        }
    }
    lines
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Statistics about the slice.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SliceStats {
    /// Number of core files (usually 1).
    pub core_files: usize,
    /// Total LOC in core layer.
    pub core_loc: usize,
    /// Number of dependency files.
    pub deps_files: usize,
    /// Total LOC in deps layer.
    pub deps_loc: usize,
    /// Number of consumer files.
    pub consumers_files: usize,
    /// Total LOC in consumers layer.
    pub consumers_loc: usize,
    /// Total files across all layers.
    pub total_files: usize,
    /// Total LOC across all layers.
    pub total_loc: usize,
}

/// Strip common extensions from a path for matching
fn strip_extension(path: &str) -> &str {
    // Common extensions that may be omitted in imports
    const EXTENSIONS: &[&str] = &[
        ".tsx", ".ts", ".jsx", ".js", ".mjs", ".cjs", ".rs", ".py", ".css", ".scss", ".sass",
    ];
    for ext in EXTENSIONS {
        if let Some(stripped) = path.strip_suffix(ext) {
            return stripped;
        }
    }
    path
}

/// Follow resolved re-export bindings, not arbitrary consumers of a facade.
/// The queue carries the exported name at each hop so aliases and mixed barrels
/// cannot turn consumers of unrelated bindings into consumers of the target.
/// Re-export/barrel semantics are per language family: a `pub use` in Rust and
/// an `export * from` in TypeScript are unrelated mechanisms. Slicing a Swift
/// or Rust file must not be warned about snapshot-global unresolved JS/TS
/// barrels it can never be consumed through (and vice versa).
fn reexport_family(language: &str) -> &str {
    match language {
        "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "typescript" | "javascript" | "vue"
        | "svelte" | "astro" | "flow" => "js",
        other => other,
    }
}

fn collect_reexport_consumers(
    snapshot: &Snapshot,
    target: &FileAnalysis,
) -> (HashMap<String, usize>, ConsumerCoverage) {
    let target_family = reexport_family(target.language.as_str());
    let files: HashMap<_, _> = snapshot
        .files
        .iter()
        .map(|f| (f.path.as_str(), f))
        .collect();
    let mut reexported_by = HashMap::<_, Vec<_>>::new();
    let mut imported_by = HashMap::<_, Vec<_>>::new();
    let mut graph_importers = HashMap::<_, Vec<_>>::new();
    let mut coverage = ConsumerCoverage {
        status: ConsumerCoverageStatus::Modeled,
        // Same-family only: the denominator must describe the observations it
        // is paired with (see `reexport_family`).
        snapshot_reexports: snapshot
            .files
            .iter()
            .filter(|file| reexport_family(file.language.as_str()) == target_family)
            .map(|file| file.reexports.len())
            .sum(),
        ..Default::default()
    };
    let mut unresolved = 0;
    let mut missing_bindings = HashSet::new();
    let mut star_exports = HashSet::new();
    let mut unmodeled_stars = HashSet::new();
    let mut namespace_imports = HashSet::new();
    for edge in &snapshot.edges {
        graph_importers
            .entry(snapshot.normalize_path(&edge.to))
            .or_default()
            .push(edge.from.as_str());
    }
    for file in &snapshot.files {
        for reexport in &file.reexports {
            if let Some(path) = &reexport.resolved {
                reexported_by
                    .entry(snapshot.normalize_path(path))
                    .or_default()
                    .push((file, reexport));
            } else if reexport_family(file.language.as_str()) == target_family {
                unresolved += 1;
            }
        }
        for import in &file.imports {
            if let Some(path) = &import.resolved_path {
                imported_by
                    .entry(snapshot.normalize_path(path))
                    .or_default()
                    .push((file, import));
            }
        }
    }

    let mut consumers = HashMap::<String, usize>::new();
    // None is only the origin: every binding explicitly re-exported from the
    // target belongs to that file, even if its definition was not indexed.
    let mut queue = VecDeque::from([(target.path.clone(), None::<String>, 0)]);
    let mut visited = HashSet::new();
    let mut checked_coverage = HashSet::new();
    while let Some((path, name, depth)) = queue.pop_front() {
        if !visited.insert((path.clone(), name.clone())) {
            continue;
        }
        if checked_coverage.insert(path.clone()) {
            for (file, import) in imported_by.get(&path).into_iter().flatten() {
                if import.symbols.iter().any(|symbol| symbol.name == "*") {
                    namespace_imports.insert((path.clone(), file.path.clone()));
                }
            }
            for importer in graph_importers.get(&path).into_iter().flatten() {
                let has_binding = imported_by
                    .get(&path)
                    .into_iter()
                    .flatten()
                    .any(|(file, import)| file.path == *importer && !import.symbols.is_empty())
                    || reexported_by
                        .get(&path)
                        .into_iter()
                        .flatten()
                        .any(|(file, _)| file.path == *importer);
                if !has_binding
                    && (depth > 0
                        || files
                            .get(importer)
                            .is_some_and(|file| !file.reexports.is_empty()))
                {
                    missing_bindings.insert((path.clone(), *importer));
                }
            }
        }
        if depth > 0 {
            consumers
                .entry(path.clone())
                .and_modify(|d| *d = (*d).min(depth))
                .or_insert(depth);
            for (file, import) in imported_by.get(&path).into_iter().flatten() {
                if file.path != target.path
                    && import.symbols.iter().any(|symbol| {
                        symbol.name == "*"
                            || name.as_deref()
                                == Some(if symbol.is_default {
                                    "default"
                                } else {
                                    &symbol.name
                                })
                    })
                {
                    consumers
                        .entry(file.path.clone())
                        .and_modify(|d| *d = (*d).min(depth + 1))
                        .or_insert(depth + 1);
                }
            }
        }

        for (barrel, reexport) in reexported_by.get(&path).into_iter().flatten() {
            if barrel.path == target.path {
                continue;
            }
            let names: Vec<String> = match &reexport.kind {
                ReexportKind::Named(pairs) => pairs
                    .iter()
                    .filter(|(original, _)| name.as_ref().is_none_or(|name| name == original))
                    .map(|(_, exported)| exported.clone())
                    .collect(),
                ReexportKind::Star => {
                    star_exports.insert((barrel.path.as_str(), path.clone()));
                    let candidates: Vec<_> = match &name {
                        Some(name) => vec![name.clone()],
                        None => files
                            .get(path.as_str())
                            .into_iter()
                            .flat_map(|file| &file.exports)
                            .filter(|export| export.kind != "default_object_member")
                            .map(|export| export.name.clone())
                            .collect(),
                    };
                    if candidates.is_empty() {
                        unmodeled_stars.insert((barrel.path.as_str(), path.clone()));
                    }
                    candidates
                        .into_iter()
                        .filter(|name| {
                            // JS export-star excludes default. Local and explicit
                            // named exports shadow wildcard bindings.
                            let js_default = name == "default"
                                && matches!(
                                    barrel.language.as_str(),
                                    "ts" | "tsx" | "js" | "jsx" | "typescript" | "javascript"
                                );
                            let shadowed_by_export = barrel
                                .exports
                                .iter()
                                .any(|export| export.name == *name && export.kind != "reexport");
                            let shadowed_by_reexport = barrel.reexports.iter().any(|other| {
                                matches!(&other.kind, ReexportKind::Named(pairs)
                                    if pairs.iter().any(|(_, exported)| exported == name))
                            });
                            !(js_default || shadowed_by_export || shadowed_by_reexport)
                        })
                        .collect()
                }
            };
            for name in names {
                queue.push_back((barrel.path.clone(), Some(name), depth + 1));
            }
        }
    }
    coverage.reachable_barrels = checked_coverage.len().saturating_sub(1);
    use ConsumerDiagnosticReason as Reason;
    use ConsumerDiagnosticScope as Scope;
    let reachable_unresolved = snapshot
        .files
        .iter()
        .filter(|file| checked_coverage.contains(&file.path))
        .flat_map(|file| &file.reexports)
        .filter(|reexport| reexport.resolved.is_none())
        .count();
    coverage.observe(Scope::TargetReachable, Reason::MissingBindingMetadata, missing_bindings.len(),
        "Import edges lack binding metadata; onward target-specific relationships are not inferred.");
    coverage.observe(
        Scope::TargetReachable,
        Reason::UnmodeledStarExports,
        unmodeled_stars.len(),
        "Wildcard source has no indexed exported names; onward relationships may be unrepresented.",
    );
    coverage.observe(Scope::TargetReachable, Reason::WildcardReexports, star_exports.len(),
        "Wildcard source/facade pairs use modeled names, not compiler resolution; export-star collisions remain uncertain.");
    coverage.observe(Scope::TargetReachable, Reason::NamespaceImports, namespace_imports.len(),
        "Namespace importer/source pairs are file relationships; member attribution remains uncertain.");
    coverage.observe(Scope::TargetReachable, Reason::UnresolvedReexports, reachable_unresolved,
        "Unresolved re-export declarations in the target or reachable facades; binding relevance remains unknown (also included in snapshot-global count).");
    coverage.observe(Scope::SnapshotGlobal, Reason::UnresolvedReexports, unresolved,
        "Unresolved re-export declarations across the snapshot; target relevance and missing target consumers are not measured.");
    (consumers, coverage)
}

impl HolographicSlice {
    /// Text-only slice for a tracked non-AST config/infra file.
    ///
    /// The file has no symbols, imports or consumers in the structural graph, so
    /// the slice carries exactly one core file (path, LOC, language) and says so
    /// in `authority_labels` / `suggested_next` rather than implying an empty
    /// dependency graph was measured. `None` when `normalized` is not a
    /// text-universe path or cannot be read under the snapshot roots.
    fn from_text_universe(snapshot: &Snapshot, normalized: &str) -> Option<Self> {
        let text = crate::text_universe::resolve_text_file(&snapshot.metadata.roots, normalized)?;
        let core = SliceFile {
            path: text.path.clone(),
            layer: "core".to_string(),
            loc: text.loc,
            language: text.language.clone(),
            kind: "config".to_string(),
            resource_kind: None,
            depth: 0,
            ignored: false,
        };
        let quoted = shell_quote(&text.path);
        Some(Self {
            target: text.path.clone(),
            consumer_coverage: ConsumerCoverage {
                status: ConsumerCoverageStatus::NotRequested,
                ..Default::default()
            },
            core: vec![core],
            deps: Vec::new(),
            consumers: Vec::new(),
            symbol_consumers: Vec::new(),
            core_symbols: Vec::new(),
            authority_labels: vec!["text-universe: tracked file, exact text only; no structural graph (symbols/imports/consumers are not modeled for this file type)".to_string()],
            suggested_next: vec![SuggestedNext {
                command: format!("loct find --literal <text> --root . # then inspect {quoted}"),
                reason: "config/infra files are indexed as literal text; search them by exact string".to_string(),
            }],
            command_bridges: Vec::new(),
            event_bridges: Vec::new(),
            stats: SliceStats {
                core_files: 1,
                core_loc: text.loc,
                deps_files: 0,
                deps_loc: 0,
                consumers_files: 0,
                consumers_loc: 0,
                total_files: 1,
                total_loc: text.loc,
            },
        })
    }

    /// Create a slice from a file path using snapshot data
    pub fn from_path(snapshot: &Snapshot, target_path: &str, config: &SliceConfig) -> Option<Self> {
        // Normalize target path (handles absolute paths, ./ prefix, backslashes)
        let normalized = snapshot.normalize_path(target_path);

        // An empty or whitespace-only target can never name a real file. Without
        // this short-circuit the suffix matcher below runs `path.ends_with("")`,
        // which is true for EVERY file: the request collapses into the
        // "Ambiguous slice target" branch and spams the whole repo file list.
        // Observed via `loct context --full --markdown`, which composes an empty
        // default target. Absent input is "no match", not "ambiguous" — return
        // None quietly instead of warning.
        if normalized.trim().is_empty() {
            return None;
        }

        // Build adjacency maps from snapshot edges
        // Note: edges may have paths with or without extensions, so we build
        // maps with both forms for flexible lookup
        let mut imports: HashMap<String, Vec<String>> = HashMap::new();
        let mut imported_by: HashMap<String, Vec<String>> = HashMap::new();

        for edge in &snapshot.edges {
            // Store with original key
            imports
                .entry(edge.from.clone())
                .or_default()
                .push(edge.to.clone());
            imported_by
                .entry(edge.to.clone())
                .or_default()
                .push(edge.from.clone());

            // Also store with stripped extension key for matching
            let from_stripped = strip_extension(&edge.from);
            let to_stripped = strip_extension(&edge.to);
            if from_stripped != edge.from {
                imports
                    .entry(from_stripped.to_string())
                    .or_default()
                    .push(edge.to.clone());
            }
            if to_stripped != edge.to {
                imported_by
                    .entry(to_stripped.to_string())
                    .or_default()
                    .push(edge.from.clone());
            }
        }

        // Find the target file in snapshot
        // Priority: exact match > ends_with match
        // Warn if multiple matches found
        let matches: Vec<_> = snapshot
            .files
            .iter()
            .filter(|f| {
                let path_normalized = f.path.trim_start_matches("./").replace('\\', "/");
                path_normalized == normalized
                    || path_normalized.ends_with(&normalized)
                    || normalized.ends_with(&path_normalized)
            })
            .collect();

        if matches.is_empty() {
            // Not an analyzer-indexed file. A tracked config/infra text file
            // (`*.conf`, `Caddyfile*`, `*.plist`, ...) that `loct tree` lists is
            // still a real target: answer with a text-only slice instead of
            // the false "not indexed" refusal.
            return Self::from_text_universe(snapshot, &normalized);
        }

        // Prefer exact repo-relative match. If the request only matched by
        // suffix and more than one file qualifies, refuse to guess: callers
        // must provide a repo-relative path to avoid cross-crate basename
        // collisions such as `src/lib.rs`.
        let exact_match = matches
            .iter()
            .find(|f| {
                let path_normalized = f.path.trim_start_matches("./").replace('\\', "/");
                path_normalized == normalized
            })
            .copied();
        let target_file = match exact_match {
            Some(file) => file,
            None if matches.len() == 1 => matches[0],
            None => {
                eprintln!(
                    "[loctree][warn] Ambiguous slice target '{}': {}. Provide a repo-relative path.",
                    target_path,
                    matches
                        .iter()
                        .map(|f| f.path.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                );
                return None;
            }
        };

        let target_path_norm = target_file.path.clone();
        // Also create stripped version for edge lookup
        let target_stripped = strip_extension(&target_path_norm).to_string();

        let mut slice = Self {
            target: target_file.path.clone(),
            core: Vec::new(),
            deps: Vec::new(),
            consumers: Vec::new(),
            consumer_coverage: ConsumerCoverage {
                status: ConsumerCoverageStatus::NotRequested,
                ..Default::default()
            },
            symbol_consumers: Vec::new(),
            core_symbols: Vec::new(),
            authority_labels: Vec::new(),
            suggested_next: Vec::new(),
            command_bridges: Vec::new(),
            event_bridges: Vec::new(),
            stats: SliceStats {
                core_files: 0,
                core_loc: 0,
                deps_files: 0,
                deps_loc: 0,
                consumers_files: 0,
                consumers_loc: 0,
                total_files: 0,
                total_loc: 0,
            },
        };

        // Layer 1: Core - the target file itself
        slice
            .core
            .push(SliceFile::from_analysis(target_file, "core", 0));
        slice.core_symbols = collect_core_symbols(target_file, config.include_locals);

        // Layer 2: Deps - files imported by target (BFS).
        // Depth 0 is the target file alone: do not enqueue dependencies.
        let mut visited: HashSet<String> = HashSet::new();
        let mut queue: VecDeque<(String, usize)> = VecDeque::new();

        visited.insert(target_path_norm.clone());
        visited.insert(target_stripped.clone());

        // Try lookup with both full path and stripped path
        let direct_deps: Vec<String> = if config.max_depth == 0 {
            Vec::new()
        } else {
            imports
                .get(&target_path_norm)
                .into_iter()
                .chain(imports.get(&target_stripped))
                .flatten()
                .cloned()
                .collect()
        };

        for dep in direct_deps {
            let dep_stripped = strip_extension(&dep).to_string();
            if !visited.contains(&dep) && !visited.contains(&dep_stripped) {
                queue.push_back((dep.clone(), 1));
                visited.insert(dep);
                visited.insert(dep_stripped);
            }
        }

        while let Some((path, depth)) = queue.pop_front() {
            if depth > config.max_depth {
                continue;
            }

            // Find matching file in snapshot (try exact match first, then stripped)
            let file = snapshot
                .files
                .iter()
                .find(|f| f.path == path || strip_extension(&f.path) == path);

            if let Some(file) = file {
                slice
                    .deps
                    .push(SliceFile::from_analysis(file, "deps", depth));
            }

            // Go deeper for transitive deps
            if depth < config.max_depth {
                let path_stripped = strip_extension(&path).to_string();
                let transitive: Vec<String> = imports
                    .get(&path)
                    .into_iter()
                    .chain(imports.get(&path_stripped))
                    .flatten()
                    .cloned()
                    .collect();

                for dep in transitive {
                    let dep_stripped = strip_extension(&dep).to_string();
                    if !visited.contains(&dep) && !visited.contains(&dep_stripped) {
                        queue.push_back((dep.clone(), depth + 1));
                        visited.insert(dep);
                        visited.insert(dep_stripped);
                    }
                }
            }
        }

        // Layer 3: Direct graph consumers plus target-specific re-export chains.
        // max_depth bounds dependencies; consumers retain their actual hop depths.
        if config.include_consumers {
            let (mut all_consumers, coverage) = collect_reexport_consumers(snapshot, target_file);
            slice.consumer_coverage = coverage;
            let is_target_consumer = |consumer_path: &str| {
                consumer_path == target_path_norm.as_str()
                    || strip_extension(consumer_path) == target_stripped.as_str()
            };

            // Start with direct consumers
            let direct_consumers: Vec<String> = imported_by
                .get(&target_path_norm)
                .into_iter()
                .chain(imported_by.get(&target_stripped))
                .flatten()
                .cloned()
                .collect();

            for consumer in direct_consumers {
                if is_target_consumer(&consumer) {
                    continue;
                }
                all_consumers.insert(consumer, 1);
            }

            // Convert consumer paths to SliceFile objects
            for (consumer_path, depth) in all_consumers {
                if is_target_consumer(&consumer_path) {
                    continue;
                }
                let file = snapshot
                    .files
                    .iter()
                    .find(|f| f.path == consumer_path || strip_extension(&f.path) == consumer_path);

                if let Some(file) = file {
                    // Full and extensionless graph paths can identify the same file.
                    if let Some(existing) = slice.consumers.iter_mut().find(|c| c.path == file.path)
                    {
                        existing.depth = existing.depth.min(depth);
                    } else {
                        slice
                            .consumers
                            .push(SliceFile::from_analysis(file, "consumers", depth));
                    }
                }
            }
        }

        // Symbol-graph consumer layer (Wave C-1): files using symbols defined
        // in the target without importing it. Included with consumers — this
        // is the only consumer surface for same-module Swift, where
        // `include_consumers` over import edges finds nothing.
        if config.include_consumers
            && let Some(graph) = &snapshot.symbol_graph
        {
            let target_as_path = PathBuf::from(&target_path_norm);
            for (consumer_path, symbols) in graph.file_symbol_consumers(&target_as_path) {
                let file = snapshot
                    .files
                    .iter()
                    .find(|f| f.path == consumer_path || strip_extension(&f.path) == consumer_path);
                slice.symbol_consumers.push(SymbolConsumer {
                    path: consumer_path,
                    loc: file.map(|f| f.loc).unwrap_or_default(),
                    language: file.map(|f| f.language.clone()).unwrap_or_default(),
                    symbols,
                });
            }
        }
        slice.authority_labels = authority_labels(!slice.symbol_consumers.is_empty());
        slice.suggested_next = suggested_next_for_symbols(
            format!("loct impact {}", shell_quote(&slice.target)),
            &slice.core_symbols,
        );

        // Collect command bridges involving this file
        for bridge in &snapshot.command_bridges {
            let involves_target = bridge
                .frontend_calls
                .iter()
                .any(|(f, _)| f == &target_path_norm || strip_extension(f) == target_stripped)
                || bridge
                    .backend_handler
                    .as_ref()
                    .map(|(f, _)| f == &target_path_norm || strip_extension(f) == target_stripped)
                    .unwrap_or(false);
            if involves_target {
                slice.command_bridges.push(bridge.name.clone());
            }
        }

        // Collect event bridges involving this file
        for bridge in &snapshot.event_bridges {
            let involves_target =
                bridge.emits.iter().any(|(f, _, _)| {
                    f == &target_path_norm || strip_extension(f) == target_stripped
                }) || bridge
                    .listens
                    .iter()
                    .any(|(f, _)| f == &target_path_norm || strip_extension(f) == target_stripped);
            if involves_target {
                slice.event_bridges.push(bridge.name.clone());
            }
        }

        // Calculate stats
        slice.stats.core_files = slice.core.len();
        slice.stats.core_loc = slice.core.iter().map(|f| f.loc).sum();
        slice.stats.deps_files = slice.deps.len();
        slice.stats.deps_loc = slice.deps.iter().map(|f| f.loc).sum();
        slice.stats.consumers_files = slice.consumers.len();
        slice.stats.consumers_loc = slice.consumers.iter().map(|f| f.loc).sum();
        slice.stats.total_files =
            slice.stats.core_files + slice.stats.deps_files + slice.stats.consumers_files;
        slice.stats.total_loc =
            slice.stats.core_loc + slice.stats.deps_loc + slice.stats.consumers_loc;

        // Sort deps by depth, then by path
        slice
            .deps
            .sort_by(|a, b| a.depth.cmp(&b.depth).then(a.path.cmp(&b.path)));
        slice.consumers.sort_by(|a, b| a.path.cmp(&b.path));

        Some(slice)
    }

    /// Print slice in human-readable format
    pub fn print(&self) {
        println!("Slice for: {}", self.target);
        println!();
        for note in self
            .consumer_coverage
            .notes_for(ConsumerDiagnosticScope::SnapshotGlobal)
        {
            println!("{note}");
        }
        for note in self
            .consumer_coverage
            .notes_for(ConsumerDiagnosticScope::TargetReachable)
        {
            println!("{note}");
        }

        println!(
            "Core ({} files, {} LOC):",
            self.stats.core_files, self.stats.core_loc
        );
        for f in &self.core {
            println!(
                "  {} ({} LOC, {}){}",
                f.path,
                f.loc,
                f.descriptor(),
                f.ignored_tag()
            );
        }

        if !self.core_symbols.is_empty() {
            println!("\nCore symbols ({}):", self.core_symbols.len());
            for symbol in &self.core_symbols {
                let line = symbol
                    .line
                    .map(|line| line.to_string())
                    .unwrap_or_else(|| "?".to_string());
                println!(
                    "  {}:{} {} {} [{}]",
                    symbol.file, line, symbol.kind, symbol.name, symbol.authority
                );
            }
        }

        println!(
            "\nDeps ({} files, {} LOC):",
            self.stats.deps_files, self.stats.deps_loc
        );

        for f in &self.deps {
            let indent = "  ".repeat(f.depth);
            println!(
                "{}[d{}] {} ({} LOC, {}){}",
                indent,
                f.depth,
                f.path,
                f.loc,
                f.descriptor(),
                f.ignored_tag()
            );
        }

        if !self.consumers.is_empty() {
            println!(
                "\nConsumers ({} files, {} LOC):",
                self.stats.consumers_files, self.stats.consumers_loc
            );

            for f in &self.consumers {
                println!(
                    "  {} ({} LOC, {}){}",
                    f.path,
                    f.loc,
                    f.descriptor(),
                    f.ignored_tag()
                );
            }
        }

        if !self.symbol_consumers.is_empty() {
            println!(
                "\nSymbol consumers ({} files, heuristic):",
                self.symbol_consumers.len()
            );
            for c in &self.symbol_consumers {
                println!(
                    "  {} ({} LOC, {}) via {}",
                    c.path,
                    c.loc,
                    if c.language.is_empty() {
                        "?"
                    } else {
                        c.language.as_str()
                    },
                    c.symbols.join(", ")
                );
            }
        }

        if !self.command_bridges.is_empty() {
            println!("\nCommand bridges: {}", self.command_bridges.join(", "));
        }

        if !self.event_bridges.is_empty() {
            println!("Event bridges: {}", self.event_bridges.join(", "));
        }

        if !self.suggested_next.is_empty() {
            println!("\nsuggested next:");
            for step in &self.suggested_next {
                println!("  {}  # {}", step.command, step.reason);
            }
        }

        println!(
            "\nTotal: {} files, {} LOC",
            self.stats.total_files, self.stats.total_loc
        );
    }

    /// Output as JSON
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "target": self.target,
            "core": self.core,
            "deps": self.deps,
            "consumers": self.consumers,
            "consumerCoverage": self.consumer_coverage,
            "symbolConsumers": self.symbol_consumers,
            "coreSymbols": self.core_symbols,
            "authorityLabels": self.authority_labels,
            "suggestedNext": self.suggested_next,
            "commandBridges": self.command_bridges,
            "eventBridges": self.event_bridges,
            "stats": self.stats,
        })
    }
}

/// Build a synthetic snapshot leaf for an untracked file that exists on disk.
/// Used by `--include-untracked` so `slice` can bind without a full rescan.
/// The overlay reads straight from the filesystem, so it must re-apply the
/// gates a scan would: containment under the repo root plus the ignore rules
/// (`.loctignore` patterns, then the gitignore verdict) — otherwise ignored
/// secrets (`.env`, keys) could be pulled into the slice.
fn synthetic_untracked_slice_leaf(
    root: &Path,
    target: &str,
    ignore_matchers: &crate::fs_utils::IgnoreMatchers,
    git_checker: Option<&crate::fs_utils::GitIgnoreChecker>,
) -> Option<FileAnalysis> {
    let candidate = match assemble_slice_target_path(target) {
        Ok(raw) if raw.is_absolute() => raw,
        Ok(raw) => root.join(raw),
        Err(_) => return None,
    };
    if !candidate.is_file() {
        return None;
    }
    // Containment: absolute targets or `..` segments must not read files
    // outside the repo root.
    crate::fs_utils::SanitizedPath::within(root, &candidate).ok()?;
    // Ignore gates (mirror of `should_ignore` in fs_utils).
    if ignore_matchers
        .ignore_paths
        .iter()
        .any(|ignored| candidate.starts_with(ignored))
    {
        return None;
    }
    if let Some(globs) = &ignore_matchers.ignore_globs
        && globs.is_match(&candidate)
    {
        return None;
    }
    if let Some(checker) = git_checker
        && checker.is_ignored(&candidate)
    {
        return None;
    }
    let rel = candidate
        .strip_prefix(root)
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| target.trim_start_matches("./").replace('\\', "/"));
    let text = std::fs::read_to_string(&candidate).ok()?;
    let loc = text.lines().count();
    let language = candidate
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("unknown")
        .to_string();
    Some(FileAnalysis {
        path: rel.clone(),
        loc,
        language,
        ..FileAnalysis::new(rel)
    })
}

/// Run slice command
pub fn run_slice(
    root: &Path,
    target: &str,
    include_consumers: bool,
    json_output: bool,
    parsed: &ParsedArgs,
) -> io::Result<()> {
    let target_path = assemble_slice_target_path(target)?;
    // Anchor on the provided root only — never fall back to process cwd when
    // an explicit `--root` was given (cwd pollution used to re-home agent
    // slices onto a different project). Resolution order:
    //   1) intentional loctree project under `root`
    //   2) git checkout containing `root` (walk up for `.git`)
    // No git ⇒ hard refuse (never auto-scan bare folders or `/`).
    let effective_root = match Snapshot::find_loctree_root(root) {
        Some(r) => {
            // Still require the loctree root to sit in a git checkout (unless
            // --force-non-git / LOCT_ALLOW_NON_GIT_ROOT).
            crate::snapshot::require_git_scan_root_with(&r, parsed.force_non_git)?;
            r
        }
        None => crate::snapshot::require_git_scan_root_with(root, parsed.force_non_git)?,
    };

    // Reject invalid targets before any cold, drift, or override acquisition.
    let candidate = root.join(target_path);
    if crate::fs_utils::SanitizedPath::within(&effective_root, &candidate).is_err()
        || !candidate.is_file()
    {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "refused: slice target '{}' does not exist as a file under '{}' — refusing auto-scan",
                target,
                effective_root.display()
            ),
        ));
    }

    let acquire_options = crate::snapshot::AcquireOptions {
        fresh: parsed.slice_rescan || parsed.slice_acquire_options.fresh,
        json: json_output,
        print_scan_summary: !(json_output || parsed.slice_acquire_options.quiet),
        force_non_git: parsed.force_non_git,
        include_ignored: parsed.include_ignored,
        ..parsed.slice_acquire_options.clone()
    };
    let mut snapshot = crate::snapshot::acquire_snapshot(
        std::slice::from_ref(&effective_root),
        crate::snapshot::SnapshotReusePolicy::Strict,
        &acquire_options,
    )?;

    let config = SliceConfig {
        include_consumers,
        max_depth: parsed.max_depth.unwrap_or(2),
        include_locals: parsed.slice_include_locals,
    };

    if parsed.include_untracked && HolographicSlice::from_path(&snapshot, target, &config).is_none()
    {
        // The untracked overlay bypasses the scan pipeline, so re-apply the
        // scan-side rules here: .loctignore + .gitignore (and containment
        // under the root inside synthetic_untracked_slice_leaf).
        let mut ignore_patterns = parsed.ignore_patterns.clone();
        ignore_patterns.extend(crate::fs_utils::load_loctreeignore(&effective_root));
        let ignore_matchers =
            crate::fs_utils::build_ignore_matchers(&ignore_patterns, &effective_root);
        let git_checker = crate::fs_utils::GitIgnoreChecker::new(&effective_root);
        if let Some(leaf) = synthetic_untracked_slice_leaf(
            &effective_root,
            target,
            &ignore_matchers,
            git_checker.as_ref(),
        ) {
            snapshot.files.push(leaf);
        }
    }

    let slice = match HolographicSlice::from_path(&snapshot, target, &config) {
        Some(s) => s,
        None => {
            eprintln!();
            eprintln!("[ERR] Target file '{}' not found in snapshot.", target);
            eprintln!();
            let target_path = assemble_slice_target_path(target)
                .map(|raw| {
                    if raw.is_absolute() {
                        raw
                    } else {
                        effective_root.join(raw)
                    }
                })
                .ok();
            if let Some(target_path) = target_path
                && target_path.exists()
                && let Ok(sanitized) =
                    crate::fs_utils::SanitizedPath::within(&effective_root, &target_path)
                && let Some(note) =
                    crate::fs_utils::explain_ignore_for_path(&effective_root, sanitized.as_path())
            {
                eprintln!("   Detected exclusion: {note}");
                eprintln!();
            }
            eprintln!("   Possible causes:");
            eprintln!("   - File path is incorrect or uses wrong case");
            eprintln!("   - File was added after last snapshot (run `loctree` to update)");
            eprintln!("   - File is excluded by .gitignore or .loctignore");
            eprintln!(
                "   - File is untracked; pass --include-untracked to slice it without a full rescan"
            );
            eprintln!();
            std::process::exit(1);
        }
    };

    if json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(&slice.to_json())
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?
        );
    } else {
        slice.print();
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::{EventBridge, GraphEdge, Snapshot, SnapshotMetadata};
    use crate::types::FileAnalysis;

    fn create_test_snapshot() -> Snapshot {
        Snapshot {
            cache_lease: Default::default(),
            metadata: SnapshotMetadata {
                schema_version: crate::snapshot::SNAPSHOT_SCHEMA_VERSION.to_string(),
                analysis_generation: crate::snapshot::ANALYSIS_GENERATION.to_string(),
                analysis_profile: String::new(),
                generated_at: "2025-01-01T00:00:00Z".to_string(),
                roots: vec!["/test".to_string()],
                languages: ["rust".to_string()].into_iter().collect(),
                file_count: 4,
                total_loc: 400,
                scan_duration_ms: 100,
                resolver_config: None,
                manifest_summary: Vec::new(),
                entrypoints: Vec::new(),
                entrypoint_drift: crate::snapshot::EntrypointDriftSummary::default(),
                git_repo: None,
                git_owner_repo: None,
                git_branch: None,
                git_commit: None,
                git_scan_id: None,
            },
            files: vec![
                FileAnalysis {
                    path: "src/main.rs".to_string(),
                    loc: 100,
                    language: "rust".to_string(),
                    ..FileAnalysis::new("src/main.rs".to_string())
                },
                FileAnalysis {
                    path: "src/lib.rs".to_string(),
                    loc: 150,
                    language: "rust".to_string(),
                    ..FileAnalysis::new("src/lib.rs".to_string())
                },
                FileAnalysis {
                    path: "src/utils.rs".to_string(),
                    loc: 80,
                    language: "rust".to_string(),
                    ..FileAnalysis::new("src/utils.rs".to_string())
                },
                FileAnalysis {
                    path: "src/tests.rs".to_string(),
                    loc: 70,
                    language: "rust".to_string(),
                    ..FileAnalysis::new("src/tests.rs".to_string())
                },
            ],
            edges: vec![
                GraphEdge {
                    from: "src/main.rs".to_string(),
                    to: "src/lib.rs".to_string(),
                    label: "import".to_string(),
                },
                GraphEdge {
                    from: "src/lib.rs".to_string(),
                    to: "src/utils.rs".to_string(),
                    label: "import".to_string(),
                },
                GraphEdge {
                    from: "src/tests.rs".to_string(),
                    to: "src/lib.rs".to_string(),
                    label: "import".to_string(),
                },
            ],
            export_index: Default::default(),
            command_bridges: vec![],
            event_bridges: vec![EventBridge {
                name: "test_event".to_string(),
                emits: vec![("src/lib.rs".to_string(), 10, "emit".to_string())],
                listens: vec![("src/main.rs".to_string(), 20)],
                is_fe_sync: false,
                same_file_sync: false,
            }],
            barrels: vec![],
            semantic_facts: None,
            symbol_graph: None,
            scan_diagnostics: None,
        }
    }

    #[test]
    fn test_slice_core_only() {
        let snapshot = create_test_snapshot();
        let config = SliceConfig::default();

        let slice = HolographicSlice::from_path(&snapshot, "src/lib.rs", &config)
            .expect("slice src/lib.rs");

        assert_eq!(slice.target, "src/lib.rs");
        assert_eq!(slice.core.len(), 1);
        assert_eq!(slice.core[0].path, "src/lib.rs");
        assert_eq!(slice.stats.core_loc, 150);
    }

    #[test]
    fn test_slice_with_deps() {
        let snapshot = create_test_snapshot();
        let config = SliceConfig::default();

        let slice = HolographicSlice::from_path(&snapshot, "src/lib.rs", &config)
            .expect("slice src/lib.rs");

        // lib.rs imports utils.rs
        assert_eq!(slice.deps.len(), 1);
        assert_eq!(slice.deps[0].path, "src/utils.rs");
        assert_eq!(slice.deps[0].depth, 1);
    }

    #[test]
    fn test_slice_with_consumers() {
        let snapshot = create_test_snapshot();
        let config = SliceConfig {
            include_consumers: true,
            ..Default::default()
        };

        let slice = HolographicSlice::from_path(&snapshot, "src/lib.rs", &config)
            .expect("slice src/lib.rs with consumers");

        // lib.rs is imported by main.rs and tests.rs
        assert_eq!(slice.consumers.len(), 2);
        let consumer_paths: Vec<_> = slice.consumers.iter().map(|f| f.path.as_str()).collect();
        assert!(consumer_paths.contains(&"src/main.rs"));
        assert!(consumer_paths.contains(&"src/tests.rs"));
    }

    #[test]
    fn test_slice_transitive_deps() {
        let snapshot = create_test_snapshot();
        let config = SliceConfig {
            include_consumers: false,
            max_depth: 2,
            ..Default::default()
        };

        let slice = HolographicSlice::from_path(&snapshot, "src/main.rs", &config)
            .expect("slice src/main.rs with transitive deps");

        // main.rs -> lib.rs (depth 1) -> utils.rs (depth 2)
        assert_eq!(slice.deps.len(), 2);
        let dep_paths: Vec<_> = slice.deps.iter().map(|f| f.path.as_str()).collect();
        assert!(dep_paths.contains(&"src/lib.rs"));
        assert!(dep_paths.contains(&"src/utils.rs"));
    }

    #[test]
    fn slice_depth_zero_keeps_only_the_target_file() {
        let snapshot = create_test_snapshot();
        let config = SliceConfig {
            max_depth: 0,
            include_consumers: false,
            include_locals: false,
        };
        let slice =
            HolographicSlice::from_path(&snapshot, "src/lib.rs", &config).expect("depth 0 slice");
        assert_eq!(slice.core.len(), 1);
        assert!(
            slice.deps.is_empty(),
            "depth 0 must not expand dependencies: {:?}",
            slice.deps.iter().map(|file| &file.path).collect::<Vec<_>>()
        );
        assert!(slice.consumers.is_empty());

        let with_consumers = SliceConfig {
            max_depth: 0,
            include_consumers: true,
            include_locals: false,
        };
        let slice = HolographicSlice::from_path(&snapshot, "src/lib.rs", &with_consumers)
            .expect("depth 0 slice with consumers");
        assert!(
            slice.deps.is_empty(),
            "consumers do not reopen dependency expansion"
        );
        assert!(
            !slice.consumers.is_empty(),
            "include_consumers still reports importers of the target"
        );
    }

    #[test]
    fn test_slice_event_bridges() {
        let snapshot = create_test_snapshot();
        let config = SliceConfig::default();

        let slice = HolographicSlice::from_path(&snapshot, "src/lib.rs", &config)
            .expect("slice src/lib.rs");

        // lib.rs emits test_event
        assert_eq!(slice.event_bridges.len(), 1);
        assert_eq!(slice.event_bridges[0], "test_event");
    }

    #[test]
    fn slice_json_exposes_core_symbols_authority_and_suggested_next() {
        let mut snapshot = create_test_snapshot();
        let lib = snapshot
            .files
            .iter_mut()
            .find(|file| file.path == "src/lib.rs")
            .expect("fixture lib.rs");
        lib.exports.push(crate::types::ExportSymbol {
            name: "load_patient".to_string(),
            kind: "function".to_string(),
            export_type: "named".to_string(),
            line: Some(12),
            params: Vec::new(),
            symbol_id: Default::default(),
            access: String::new(),
        });
        lib.local_symbols.push(crate::types::LocalSymbol {
            name: "PatientCache".to_string(),
            kind: "struct".to_string(),
            line: Some(24),
            context: "struct PatientCache;".to_string(),
            is_exported: false,
        });

        let slice = HolographicSlice::from_path(&snapshot, "src/lib.rs", &SliceConfig::default())
            .expect("slice src/lib.rs");
        let json = slice.to_json();

        let symbols = json["coreSymbols"].as_array().expect("coreSymbols array");
        assert!(
            symbols.iter().any(|symbol| {
                symbol["name"] == "load_patient"
                    && symbol["file"] == "src/lib.rs"
                    && symbol["line"] == 12
                    && symbol["authority"] == "LoctreeDerived"
            }),
            "slice should expose exported core symbols with file:line authority: {json}"
        );
        assert!(
            symbols
                .iter()
                .all(|symbol| symbol["name"] != "PatientCache"),
            "default slice omits local symbols until include_locals: {json}"
        );
        let with_locals = HolographicSlice::from_path(
            &snapshot,
            "src/lib.rs",
            &SliceConfig {
                include_locals: true,
                ..Default::default()
            },
        )
        .expect("slice with locals");
        assert!(
            with_locals
                .core_symbols
                .iter()
                .any(|symbol| symbol.name == "PatientCache" && symbol.line == Some(24)),
            "include_locals restores local core symbols"
        );
        assert_eq!(
            json["authorityLabels"]
                .as_array()
                .expect("authorityLabels")
                .iter()
                .filter_map(|value| value.as_str())
                .collect::<Vec<_>>(),
            vec!["RepoVerified", "LoctreeDerived"]
        );
        assert!(
            json["suggestedNext"]
                .as_array()
                .expect("suggestedNext")
                .iter()
                .any(|step| step["command"] == "loct occurrences 'load_patient' --json"),
            "slice should suggest concrete next Loctree moves: {json}"
        );
    }

    #[test]
    fn no_consumers_hides_both_import_and_symbol_layers() {
        let mut snapshot = create_test_snapshot();
        let mut graph = crate::symbols::SymbolGraph::default();
        graph.symbols.push(
            serde_json::from_value(serde_json::json!({
                "id": "lib::run", "language": "swift", "kind": "func",
                "name": "run", "file": "src/lib.rs", "provenance": "tree_sitter"
            }))
            .expect("definition"),
        );
        graph.occurrences.push(crate::symbols::SymbolOccurrence {
            symbol_id: "lib::run".into(),
            file: "src/main.rs".into(),
            range: Default::default(),
            role: crate::symbols::OccurrenceRole::Call,
            confidence: crate::symbols::Confidence::Heuristic,
            engine: crate::symbols::SymbolProvenance::TreeSitter,
        });
        snapshot.symbol_graph = Some(graph);
        let full = HolographicSlice::from_path(&snapshot, "src/lib.rs", &SliceConfig::default())
            .expect("default slice");
        assert!(
            !full.consumers.is_empty(),
            "fixture must exercise import consumers"
        );
        assert_eq!(full.symbol_consumers.len(), 1);

        let bounded = HolographicSlice::from_path(
            &snapshot,
            "src/lib.rs",
            &SliceConfig {
                include_consumers: false,
                ..Default::default()
            },
        )
        .expect("bounded slice");
        assert!(bounded.consumers.is_empty());
        assert!(bounded.symbol_consumers.is_empty());
        assert_eq!(bounded.core.len(), full.core.len());
        assert_eq!(bounded.deps.len(), full.deps.len());
    }

    #[test]
    fn test_slice_not_found() {
        let snapshot = create_test_snapshot();
        let config = SliceConfig::default();

        let slice = HolographicSlice::from_path(&snapshot, "nonexistent.rs", &config);
        assert!(slice.is_none());
    }

    #[test]
    fn test_slice_refuses_ambiguous_suffix_target() {
        let mut snapshot = create_test_snapshot();
        snapshot.files.push(FileAnalysis {
            path: "crates/nested/src/lib.rs".to_string(),
            loc: 55,
            language: "rust".to_string(),
            ..FileAnalysis::new("crates/nested/src/lib.rs".to_string())
        });
        let config = SliceConfig::default();

        let ambiguous = HolographicSlice::from_path(&snapshot, "lib.rs", &config);
        assert!(
            ambiguous.is_none(),
            "bare basename must not guess between duplicate lib.rs files"
        );

        let exact = HolographicSlice::from_path(&snapshot, "src/lib.rs", &config)
            .expect("exact repo-relative path should still resolve");
        assert_eq!(exact.target, "src/lib.rs");
    }

    #[test]
    fn test_slice_empty_target_is_absent_not_ambiguous() {
        // An empty / whitespace target must resolve to None WITHOUT tripping the
        // "Ambiguous slice target" branch. Regression for the 2026-06-26
        // private contributor feedback report: `loct context --full --markdown` composed an empty
        // default target, `path.ends_with("")` matched every file, and the slicer
        // spammed the whole repo list as an ambiguity warning.
        let snapshot = create_test_snapshot();
        let config = SliceConfig::default();

        for target in ["", "   ", "\t", "./"] {
            assert!(
                HolographicSlice::from_path(&snapshot, target, &config).is_none(),
                "empty/whitespace target {target:?} must be a quiet None, not ambiguous"
            );
        }
    }

    #[test]
    fn test_slice_stats() {
        let snapshot = create_test_snapshot();
        let config = SliceConfig {
            include_consumers: true,
            max_depth: 1,
            ..Default::default()
        };

        let slice = HolographicSlice::from_path(&snapshot, "src/lib.rs", &config)
            .expect("slice src/lib.rs for stats");

        assert_eq!(slice.stats.core_files, 1);
        assert_eq!(slice.stats.core_loc, 150); // lib.rs
        assert_eq!(slice.stats.deps_files, 1); // utils.rs
        assert_eq!(slice.stats.deps_loc, 80);
        assert_eq!(slice.stats.consumers_files, 2); // main.rs, tests.rs
        assert_eq!(slice.stats.consumers_loc, 170); // 100 + 70
        assert_eq!(slice.stats.total_files, 4);
        assert_eq!(slice.stats.total_loc, 400);
    }

    #[test]
    fn test_slice_config_default() {
        let config = SliceConfig::default();
        assert!(config.include_consumers);
        assert_eq!(config.max_depth, 2);
    }

    #[test]
    fn test_slice_file_fields() {
        let file = SliceFile {
            path: "src/main.rs".to_string(),
            layer: "core".to_string(),
            loc: 100,
            language: "rust".to_string(),
            kind: "code".to_string(),
            resource_kind: None,
            depth: 0,
            ignored: false,
        };
        assert_eq!(file.path, "src/main.rs");
        assert_eq!(file.layer, "core");
        assert_eq!(file.loc, 100);
        assert_eq!(file.language, "rust");
        assert_eq!(file.depth, 0);
    }

    #[test]
    fn test_slice_stats_default() {
        let stats = SliceStats {
            core_files: 0,
            core_loc: 0,
            deps_files: 0,
            deps_loc: 0,
            consumers_files: 0,
            consumers_loc: 0,
            total_files: 0,
            total_loc: 0,
        };
        assert_eq!(stats.total_files, 0);
        assert_eq!(stats.total_loc, 0);
    }

    #[test]
    fn test_slice_depth_limit() {
        let snapshot = create_test_snapshot();
        let config = SliceConfig {
            include_consumers: false,
            max_depth: 1, // Only direct deps
            ..Default::default()
        };

        let slice = HolographicSlice::from_path(&snapshot, "src/main.rs", &config)
            .expect("slice src/main.rs with depth 1");

        // main.rs -> lib.rs (depth 1), but utils.rs (depth 2) should be excluded
        assert_eq!(slice.deps.len(), 1);
        assert_eq!(slice.deps[0].path, "src/lib.rs");
    }

    #[test]
    fn test_slice_no_deps() {
        let snapshot = create_test_snapshot();
        let config = SliceConfig::default();

        // utils.rs has no outgoing edges, so no deps
        let slice = HolographicSlice::from_path(&snapshot, "src/utils.rs", &config)
            .expect("slice src/utils.rs");

        assert!(slice.deps.is_empty());
    }

    #[test]
    fn test_slice_command_bridges_empty() {
        let snapshot = create_test_snapshot();
        let config = SliceConfig::default();

        let slice = HolographicSlice::from_path(&snapshot, "src/utils.rs", &config)
            .expect("slice src/utils.rs");

        // No command bridges in this test snapshot
        assert!(slice.command_bridges.is_empty());
    }

    #[test]
    fn test_slice_serde_roundtrip() {
        let slice = HolographicSlice {
            target: "src/main.rs".to_string(),
            core: vec![SliceFile {
                path: "src/main.rs".to_string(),
                layer: "core".to_string(),
                loc: 100,
                language: "rust".to_string(),
                kind: "code".to_string(),
                resource_kind: None,
                depth: 0,
                ignored: false,
            }],
            deps: vec![],
            consumers: vec![],
            consumer_coverage: ConsumerCoverage::default(),
            symbol_consumers: vec![],
            core_symbols: vec![],
            authority_labels: vec![],
            suggested_next: vec![],
            command_bridges: vec![],
            event_bridges: vec![],
            stats: SliceStats {
                core_files: 1,
                core_loc: 100,
                deps_files: 0,
                deps_loc: 0,
                consumers_files: 0,
                consumers_loc: 0,
                total_files: 1,
                total_loc: 100,
            },
        };

        let json = serde_json::to_string(&slice).expect("serialize");
        let deser: HolographicSlice = serde_json::from_str(&json).expect("deserialize");

        assert_eq!(deser.target, "src/main.rs");
        assert_eq!(deser.core.len(), 1);
        assert_eq!(deser.stats.core_loc, 100);
        let mut legacy = serde_json::to_value(&slice).expect("serialize legacy fixture");
        legacy
            .as_object_mut()
            .expect("object")
            .remove("consumer_coverage");
        let legacy: HolographicSlice = serde_json::from_value(legacy).expect("old slice");
        assert_eq!(
            legacy.consumer_coverage.status,
            ConsumerCoverageStatus::NotMeasured
        );
    }

    #[test]
    fn test_slice_consumers_excludes_self_reference() {
        let snapshot = Snapshot {
            cache_lease: Default::default(),
            metadata: SnapshotMetadata {
                schema_version: crate::snapshot::SNAPSHOT_SCHEMA_VERSION.to_string(),
                analysis_generation: crate::snapshot::ANALYSIS_GENERATION.to_string(),
                analysis_profile: String::new(),
                generated_at: "2025-01-01T00:00:00Z".to_string(),
                roots: vec!["/test".to_string()],
                languages: ["rust".to_string()].into_iter().collect(),
                file_count: 2,
                total_loc: 150,
                scan_duration_ms: 100,
                resolver_config: None,
                manifest_summary: Vec::new(),
                entrypoints: Vec::new(),
                entrypoint_drift: crate::snapshot::EntrypointDriftSummary::default(),
                git_repo: None,
                git_owner_repo: None,
                git_branch: None,
                git_commit: None,
                git_scan_id: None,
            },
            files: vec![
                FileAnalysis {
                    path: "src/codex.rs".to_string(),
                    loc: 100,
                    language: "rust".to_string(),
                    ..FileAnalysis::new("src/codex.rs".to_string())
                },
                FileAnalysis {
                    path: "src/user.rs".to_string(),
                    loc: 50,
                    language: "rust".to_string(),
                    ..FileAnalysis::new("src/user.rs".to_string())
                },
            ],
            edges: vec![
                GraphEdge {
                    from: "src/codex.rs".to_string(),
                    to: "src/codex.rs".to_string(),
                    label: "import".to_string(),
                },
                GraphEdge {
                    from: "src/user.rs".to_string(),
                    to: "src/codex.rs".to_string(),
                    label: "import".to_string(),
                },
            ],
            export_index: Default::default(),
            command_bridges: vec![],
            event_bridges: vec![],
            barrels: vec![],
            semantic_facts: None,
            symbol_graph: None,
            scan_diagnostics: None,
        };

        let config = SliceConfig {
            include_consumers: true,
            ..Default::default()
        };

        let slice = HolographicSlice::from_path(&snapshot, "src/codex.rs", &config)
            .expect("slice src/codex.rs with consumers");

        assert!(
            slice.deps.is_empty(),
            "target self-import should not appear in deps"
        );
        let consumer_paths: Vec<_> = slice.consumers.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(slice.consumers.len(), 1);
        assert!(consumer_paths.contains(&"src/user.rs"));
        assert!(
            !consumer_paths.contains(&"src/codex.rs"),
            "target file must not appear as its own consumer"
        );
    }

    #[test]
    fn test_slice_reexport_requires_resolved_identity() {
        use crate::types::{ImportEntry, ImportKind, ImportSymbol, ReexportEntry};

        let mut snapshot = create_test_snapshot();
        let target = FileAnalysis::new("src/target.ts".to_string());
        let mut barrel = FileAnalysis::new("src/barrel.ts".to_string());
        barrel.reexports.push(ReexportEntry {
            source: "./target".to_string(),
            kind: ReexportKind::Named(vec![("a".to_string(), "publicA".to_string())]),
            resolved: None,
        });
        let mut user = FileAnalysis::new("src/user.ts".to_string());
        user.imports.push(ImportEntry {
            resolved_path: Some(barrel.path.clone()),
            symbols: vec![ImportSymbol {
                name: "publicA".to_string(),
                alias: Some("local".to_string()),
                is_default: false,
            }],
            ..ImportEntry::new("./barrel".to_string(), ImportKind::Static)
        });
        snapshot.files = vec![target, barrel, user];
        snapshot.edges = vec![
            GraphEdge {
                from: "src/barrel.ts".into(),
                to: "src/target.ts".into(),
                label: "reexport".into(),
            },
            GraphEdge {
                from: "src/user.ts".into(),
                to: "src/barrel.ts".into(),
                label: "import".into(),
            },
        ];

        for resolved in [None, Some("other/target.ts".to_string())] {
            let unresolved = resolved.is_none();
            snapshot.files[1].reexports[0].resolved = resolved;
            let slice =
                HolographicSlice::from_path(&snapshot, "src/target.ts", &SliceConfig::default())
                    .expect("slice");
            assert_eq!(slice.consumers.len(), 1);
            assert_eq!(slice.consumers[0].path, "src/barrel.ts");
            assert_eq!(slice.consumers[0].depth, 1);
            let coverage =
                serde_json::to_value(&slice).expect("library JSON")["consumer_coverage"].clone();
            assert_eq!(
                coverage["diagnostics"]
                    .as_array()
                    .expect("diagnostics")
                    .iter()
                    .any(|row| row["reason"] == "unresolved_reexports"
                        && row["scope"] == "snapshot_global"
                        && row["count"] == 1),
                unresolved
            );
        }

        snapshot.files[1].reexports[0].resolved = Some("src/target.ts".to_string());
        let slice =
            HolographicSlice::from_path(&snapshot, "src/target.ts", &SliceConfig::default())
                .expect("resolved slice");
        assert_eq!(slice.consumers.len(), 2);
        assert_eq!(
            slice.consumer_coverage.status,
            ConsumerCoverageStatus::Modeled
        );
        assert!(slice.consumer_coverage.diagnostics.is_empty());
        assert_eq!(
            slice
                .consumers
                .iter()
                .find(|file| file.path == "src/user.ts")
                .expect("resolved consumer")
                .depth,
            2
        );

        snapshot.files[2].imports[0].symbols.clear();
        let partial =
            HolographicSlice::from_path(&snapshot, "src/target.ts", &SliceConfig::default())
                .expect("partial slice");
        assert_eq!(
            partial.consumers.len(),
            1,
            "an edge without binding metadata is not proof of target-specific usage"
        );
        let json = serde_json::to_value(&partial).expect("serialized library slice");
        assert_eq!(json["consumer_coverage"]["status"], "partial");
        assert_eq!(
            json["consumer_coverage"]["diagnostics"][0]["reason"],
            "missing_binding_metadata"
        );
        assert_eq!(
            partial.to_json()["consumerCoverage"],
            json["consumer_coverage"]
        );
    }

    #[test]
    fn test_slice_coverage_wildcard_serialization_and_projection() {
        use crate::types::{ExportSymbol, ImportEntry, ImportKind, ImportSymbol, ReexportEntry};

        let mut snapshot = create_test_snapshot();
        let mut target = FileAnalysis::new("target.ts".into());
        target.exports = ["a", "b"]
            .into_iter()
            .map(|name| ExportSymbol {
                name: name.into(),
                kind: "var".into(),
                export_type: "named".into(),
                line: Some(1),
                params: vec![],
                symbol_id: Default::default(),
                access: String::new(),
            })
            .collect();
        let mut barrel = FileAnalysis::new("barrel.ts".into());
        barrel.reexports.push(ReexportEntry {
            source: "./target".into(),
            kind: ReexportKind::Star,
            resolved: Some(target.path.clone()),
        });
        let mut user = FileAnalysis::new("user.ts".into());
        user.imports.push(ImportEntry {
            resolved_path: Some(barrel.path.clone()),
            symbols: vec![ImportSymbol {
                name: "*".into(),
                alias: Some("api".into()),
                is_default: false,
            }],
            ..ImportEntry::new("./barrel".into(), ImportKind::Static)
        });
        snapshot.files = vec![target, barrel, user];
        snapshot.edges.clear();
        let slice = HolographicSlice::from_path(&snapshot, "target.ts", &SliceConfig::default())
            .expect("slice");
        let coverage = &slice.consumer_coverage;
        assert_eq!(coverage.status, ConsumerCoverageStatus::Partial);
        assert_eq!(coverage.reachable_barrels, 1);
        assert_eq!(coverage.snapshot_reexports, 1);
        assert_eq!(coverage.diagnostics.len(), 2);
        assert!(
            coverage
                .diagnostics
                .iter()
                .all(|diagnostic| diagnostic.count == 1)
        );
        assert_eq!(
            serde_json::to_value(&slice).expect("library JSON")["consumer_coverage"],
            slice.to_json()["consumerCoverage"]
        );

        let opts = crate::ContextOptions {
            file: Some("target.ts".into()),
            no_aicx: true,
            ..Default::default()
        };
        let structural = crate::pack::compose_structural_slice(&opts, &snapshot);
        assert_eq!(structural.consumer_coverage["target.ts"], *coverage);
        let pack =
            crate::pack::compose_context_pack_from_snapshot(&opts, Path::new("."), &snapshot)
                .expect("context pack");
        let markdown = crate::pack::format_context_pack_markdown(&pack);
        assert!(
            markdown
                .find("Consumer coverage (")
                .expect("human qualification")
                < markdown
                    .find("## Where You Are")
                    .expect("detailed enumeration")
        );
        assert_eq!(
            serde_json::to_value(&pack).expect("pack JSON")["structural"]["consumer_coverage"]["target.ts"],
            slice.to_json()["consumerCoverage"]
        );
        let no_consumers = HolographicSlice::from_path(
            &snapshot,
            "target.ts",
            &SliceConfig {
                include_consumers: false,
                ..Default::default()
            },
        )
        .expect("slice without consumers");
        assert_eq!(
            no_consumers.consumer_coverage.status,
            ConsumerCoverageStatus::NotRequested
        );
        assert!(no_consumers.consumer_coverage.diagnostics.is_empty());
    }

    #[test]
    fn test_slice_consumers_through_barrel() {
        use crate::types::{FileAnalysis, ImportEntry, ImportSymbol, ReexportEntry, ReexportKind};

        // Create a test snapshot with barrel file re-export chain:
        // Component.tsx -> features/index.ts (barrel) -> App.tsx
        let snapshot = Snapshot {
            cache_lease: Default::default(),
            metadata: SnapshotMetadata {
                schema_version: crate::snapshot::SNAPSHOT_SCHEMA_VERSION.to_string(),
                analysis_generation: crate::snapshot::ANALYSIS_GENERATION.to_string(),
                analysis_profile: String::new(),
                generated_at: "2025-01-01T00:00:00Z".to_string(),
                roots: vec!["/test".to_string()],
                languages: ["typescript".to_string()].into_iter().collect(),
                file_count: 3,
                total_loc: 300,
                scan_duration_ms: 100,
                resolver_config: None,
                manifest_summary: Vec::new(),
                entrypoints: Vec::new(),
                entrypoint_drift: crate::snapshot::EntrypointDriftSummary::default(),
                git_repo: None,
                git_owner_repo: None,
                git_branch: None,
                git_commit: None,
                git_scan_id: None,
            },
            files: vec![
                FileAnalysis {
                    path: "src/Component.tsx".to_string(),
                    loc: 100,
                    language: "typescript".to_string(),
                    ..FileAnalysis::new("src/Component.tsx".to_string())
                },
                {
                    let mut barrel = FileAnalysis {
                        path: "src/features/index.ts".to_string(),
                        loc: 10,
                        language: "typescript".to_string(),
                        ..FileAnalysis::new("src/features/index.ts".to_string())
                    };
                    barrel.reexports.push(ReexportEntry {
                        source: "../Component".to_string(),
                        kind: ReexportKind::Named(vec![(
                            "MyComponent".to_string(),
                            "MyComponent".to_string(),
                        )]),
                        resolved: Some("src/Component.tsx".to_string()),
                    });
                    barrel
                },
                FileAnalysis {
                    path: "src/App.tsx".to_string(),
                    loc: 150,
                    language: "typescript".to_string(),
                    imports: vec![ImportEntry {
                        resolved_path: Some("src/features/index.ts".to_string()),
                        symbols: vec![ImportSymbol {
                            name: "MyComponent".to_string(),
                            alias: None,
                            is_default: false,
                        }],
                        ..ImportEntry::new(
                            "./features".to_string(),
                            crate::types::ImportKind::Static,
                        )
                    }],
                    ..FileAnalysis::new("src/App.tsx".to_string())
                },
            ],
            edges: vec![
                // App.tsx imports from barrel
                GraphEdge {
                    from: "src/App.tsx".to_string(),
                    to: "src/features/index.ts".to_string(),
                    label: "import".to_string(),
                },
                // Barrel re-exports Component
                GraphEdge {
                    from: "src/features/index.ts".to_string(),
                    to: "src/Component.tsx".to_string(),
                    label: "reexport".to_string(),
                },
            ],
            export_index: Default::default(),
            command_bridges: vec![],
            event_bridges: vec![],
            barrels: vec![],
            semantic_facts: None,
            symbol_graph: None,
            scan_diagnostics: None,
        };

        let config = SliceConfig {
            include_consumers: true,
            max_depth: 2,
            ..Default::default()
        };

        let slice = HolographicSlice::from_path(&snapshot, "src/Component.tsx", &config)
            .expect("slice Component.tsx with consumers through barrel");

        // CRITICAL TEST: App.tsx should show up as a consumer of Component.tsx
        // even though it imports through the barrel file
        assert_eq!(
            slice.consumers.len(),
            2,
            "Should have both barrel and App.tsx as consumers"
        );
        let consumer_paths: Vec<_> = slice.consumers.iter().map(|f| f.path.as_str()).collect();
        assert!(
            consumer_paths.contains(&"src/App.tsx"),
            "App.tsx should be a consumer (imports through barrel)"
        );
        assert!(
            consumer_paths.contains(&"src/features/index.ts"),
            "Barrel should be a consumer (directly re-exports)"
        );

        assert_eq!(
            slice
                .consumers
                .iter()
                .find(|file| file.path == "src/App.tsx")
                .expect("App consumer")
                .depth,
            2
        );
        let mut snapshot = snapshot;
        snapshot.edges.push(GraphEdge {
            from: "src/App".to_string(),
            to: "src/Component".to_string(),
            label: "import".to_string(),
        });
        let direct = HolographicSlice::from_path(&snapshot, "src/Component.tsx", &config)
            .expect("direct and barrel slice");
        assert_eq!(direct.consumers.len(), 2);
        assert_eq!(
            direct
                .consumers
                .iter()
                .find(|file| file.path == "src/App.tsx")
                .expect("direct App consumer")
                .depth,
            1
        );
    }
}
