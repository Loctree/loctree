//! Impact analysis module for understanding consequences of file changes.
//!
//! Provides "what breaks if you modify/remove this file" analysis by traversing
//! the reverse dependency graph to find all direct and transitive consumers.
//!
//! Honesty contract (trust-repair W2-A): a zero-consumer result is *absence of
//! evidence*, not evidence of absence. Removal advice is fail-closed behind
//! [`GraphCoverage`] — until every removal-relevant surface (package manifests,
//! build scripts, CI workflows, test harnesses, framework dispatch) is proven
//! accounted for, the zero-consumer path emits
//! [`COVERAGE_INCOMPLETE_DIAGNOSTIC`] instead of removal advice. Fixtures
//! encode "coverage incomplete" simply by using `GraphCoverage::default()`
//! (all surfaces `false`); "coverage proven" fixtures set every flag `true`.

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;

use crate::snapshot::Snapshot;

/// Canonical fail-closed diagnostic for a zero-consumer result whose graph
/// coverage is unproven. Shared verbatim by CLI, MCP, and LSP surfaces so the
/// honesty contract stays in lockstep across binaries.
pub const COVERAGE_INCOMPLETE_DIAGNOSTIC: &str = "coverage incomplete; cannot assess removal";

/// Graph-coverage accounting for a single impact analysis.
///
/// The import graph only sees statically indexed source imports. Removal
/// safety additionally depends on surfaces the scanner does not yet prove:
/// package manifests, build scripts (Make targets, build.rs), CI workflows,
/// test harnesses, and framework/runtime dispatch (loaders, reflection,
/// `@main`, entrypoint registration). Every flag stays `false` until the
/// analyzer can prove that surface was accounted for — fail closed, so a
/// zero-consumer readout can never silently become removal advice.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GraphCoverage {
    /// Package manifests (Cargo.toml bins/crate roots, package.json, SwiftPM…).
    pub package_manifests: bool,
    /// Build scripts: Make targets, build.rs, justfiles, install scripts.
    pub build_scripts: bool,
    /// CI workflow references (GitHub Actions, pipelines).
    pub ci_workflows: bool,
    /// Test harnesses and fixtures that load the target outside import edges.
    pub test_harnesses: bool,
    /// Framework/runtime dispatch: loaders, reflection, `@main`, plugin registries.
    pub framework_dispatch: bool,
}

impl GraphCoverage {
    /// True only when every removal-relevant surface is proven accounted for.
    pub fn is_complete(&self) -> bool {
        self.package_manifests
            && self.build_scripts
            && self.ci_workflows
            && self.test_harnesses
            && self.framework_dispatch
    }

    /// Names of surfaces the graph has NOT proven accounted for.
    pub fn gaps(&self) -> Vec<&'static str> {
        let mut gaps = Vec::new();
        if !self.package_manifests {
            gaps.push("package manifests");
        }
        if !self.build_scripts {
            gaps.push("build scripts (Make, build.rs)");
        }
        if !self.ci_workflows {
            gaps.push("CI workflows");
        }
        if !self.test_harnesses {
            gaps.push("test harnesses");
        }
        if !self.framework_dispatch {
            gaps.push("framework/runtime dispatch");
        }
        gaps
    }
}

/// Edge labels that declare containment rather than usage. A Rust
/// `mod x;` line binds `x.rs` into the crate tree; the declaring file must
/// change when `x.rs` goes, but nothing that imports the declaring file
/// consumes `x.rs` through that line. Walking through such an edge turns
/// every module's radius into the whole crate (340 of 415 files for each
/// codescribe module, private contributor feedback (not exported) 2026-10-16).
pub const DECLARATION_EDGE_LABELS: &[&str] = &["mod"];

/// True when the reverse walk must list the consumer but not expand it.
pub fn is_declaration_edge(label: &str) -> bool {
    DECLARATION_EDGE_LABELS.contains(&label)
}

/// How the reverse walk propagated, so a reader can tell a real consumer
/// radius from crate saturation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImpactPropagation {
    /// Consumers listed through declaration (`mod`) edges. The declaration
    /// route is never expanded; an independent usage route can still expand
    /// the same file.
    pub declaration_consumers: usize,
    /// Files an unrestricted reverse walk reports — the pre-fence
    /// `total_affected`. Equals `total_affected` when no declaration edge
    /// was fenced; a much larger number names crate saturation, not usage.
    pub unrestricted_reach: usize,
    /// Affected files per depth; index 0 is depth 1.
    pub depth_histogram: Vec<usize>,
}

/// Result of impact analysis for a file
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImpactResult {
    /// Target file that was analyzed
    pub target: String,
    /// Direct consumers (files that directly import this file)
    pub direct_consumers: Vec<ImpactEntry>,
    /// Transitive consumers (files that depend on direct consumers)
    pub transitive_consumers: Vec<ImpactEntry>,
    /// Total number of affected files (direct + transitive)
    pub total_affected: usize,
    /// Maximum depth in the dependency chain
    pub max_depth: usize,
    /// True when the target itself is normally excluded by `.loctignore` and was
    /// only analyzed because the read ran with `--include-ignored`. A `.loctignore`
    /// target usually has no indexed consumers, so a zero-consumer readout on
    /// such a file says nothing about real usage.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub target_ignored: bool,
    /// Coverage accounting for the graph this result was computed from.
    /// A zero-consumer result only supports removal when every flag here is
    /// proven `true`; otherwise absence of consumers is unknown, not safety.
    #[serde(default)]
    pub coverage: GraphCoverage,
    /// Walk accounting: declaration edges fenced, unrestricted reach, depth
    /// histogram.
    #[serde(default)]
    pub propagation: ImpactPropagation,
}

/// Single file in the impact chain
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImpactEntry {
    /// File path
    pub file: String,
    /// Depth from target (1 = direct consumer, 2 = consumer of consumer, etc.)
    pub depth: usize,
    /// Import relationship label
    pub import_type: String,
    /// Path from target to this file (chain of imports)
    pub chain: Vec<String>,
}

/// Options for impact analysis
#[derive(Debug, Clone)]
pub struct ImpactOptions {
    /// Maximum depth to traverse (None = unlimited)
    pub max_depth: Option<usize>,
    /// Whether to include re-export chains
    pub include_reexports: bool,
}

impl Default for ImpactOptions {
    fn default() -> Self {
        Self {
            max_depth: None,
            include_reexports: true,
        }
    }
}

/// Analyze the impact of modifying or removing a file.
///
/// This function performs a breadth-first traversal of the reverse dependency graph
/// starting from the target file, finding all files that would be affected.
///
/// # Arguments
/// * `snapshot` - The code snapshot containing the dependency graph
/// * `target` - Path to the file to analyze
/// * `options` - Impact analysis options
///
/// # Returns
/// Impact analysis result with direct and transitive consumers
pub fn analyze_impact(snapshot: &Snapshot, target: &str, options: &ImpactOptions) -> ImpactResult {
    analyze_impact_with_edges(snapshot, target, options, &[])
}

/// Analyze the impact of modifying or removing a file, including cross-boundary
/// edges (UniFFI, XPC, Tauri, HTTP/proxy) and resolved C-family symbol-graph edges.
pub fn analyze_impact_with_edges(
    snapshot: &Snapshot,
    target: &str,
    options: &ImpactOptions,
    extra_edges: &[CrossBoundaryEdge],
) -> ImpactResult {
    // Build reverse dependency map for efficient lookup
    let reverse_deps = build_reverse_dependency_map(snapshot, extra_edges);

    // Normalize target path (handles absolute paths, ./ prefix, backslashes)
    let normalized_target = normalize_path(&snapshot.normalize_path(target));

    let walk = walk_reverse(&reverse_deps, &normalized_target, options, true);
    let total_affected = walk.direct_consumers.len() + walk.transitive_consumers.len();
    // The open walk is only needed to name what the fence removed.
    let unrestricted_reach = if walk.declaration_consumers == 0 {
        total_affected
    } else {
        let open = walk_reverse(&reverse_deps, &normalized_target, options, false);
        open.direct_consumers.len() + open.transitive_consumers.len()
    };

    let target_ignored = snapshot
        .files
        .iter()
        .any(|f| f.ignored && (f.path == target || f.path.ends_with(target)));

    ImpactResult {
        target: target.to_string(),
        direct_consumers: walk.direct_consumers,
        transitive_consumers: walk.transitive_consumers,
        total_affected,
        max_depth: walk.max_depth,
        target_ignored,
        // The snapshot import graph does not yet prove manifests, build
        // scripts, workflows, test harnesses, or framework dispatch, so
        // coverage stays all-false until dedicated analyzers land.
        coverage: GraphCoverage::default(),
        propagation: ImpactPropagation {
            declaration_consumers: walk.declaration_consumers,
            unrestricted_reach,
            depth_histogram: walk.depth_histogram,
        },
    }
}

struct ReverseWalk {
    direct_consumers: Vec<ImpactEntry>,
    transitive_consumers: Vec<ImpactEntry>,
    max_depth: usize,
    declaration_consumers: usize,
    depth_histogram: Vec<usize>,
}

/// Breadth-first reverse walk from `target`. With `fence_declarations` a
/// consumer reached over a declaration edge is recorded but not expanded.
fn walk_reverse(
    reverse_deps: &HashMap<String, Vec<(String, String)>>,
    target: &str,
    options: &ImpactOptions,
    fence_declarations: bool,
) -> ReverseWalk {
    let mut entries: HashMap<String, ImpactEntry> = HashMap::new();
    // Inclusion and expansion are separate: a declaration can list a file
    // before an independent usage path reaches it and must not poison that path.
    let mut expanded = HashSet::from([target.to_string()]);
    let mut queue = VecDeque::from([(target.to_string(), 0, vec![target.to_string()])]);
    while let Some((current, depth, chain)) = queue.pop_front() {
        if options.max_depth.is_some_and(|max| depth >= max) {
            continue;
        }
        let Some(importers) = reverse_deps.get(&current) else {
            continue;
        };
        for (importer, import_type) in importers {
            if importer == target {
                continue;
            }
            let mut new_chain = chain.clone();
            new_chain.push(importer.clone());
            let new_depth = depth + 1;
            let entry = ImpactEntry {
                file: importer.clone(),
                depth: new_depth,
                import_type: import_type.clone(),
                chain: new_chain.clone(),
            };
            match entries.get(importer) {
                Some(old)
                    if old.depth < new_depth
                        || (old.depth == new_depth && !is_declaration_edge(&old.import_type)) => {}
                _ => {
                    entries.insert(importer.clone(), entry);
                }
            }
            if fence_declarations && is_declaration_edge(import_type) {
                continue;
            }
            if expanded.insert(importer.clone()) {
                queue.push_back((importer.clone(), new_depth, new_chain));
            }
        }
    }
    let mut direct_consumers = Vec::new();
    let mut transitive_consumers = Vec::new();
    let mut depth_histogram = Vec::new();
    let mut max_depth = 0;
    let mut declaration_consumers = 0;
    for entry in entries.into_values() {
        max_depth = max_depth.max(entry.depth);
        depth_histogram.resize(max_depth, 0);
        depth_histogram[entry.depth - 1] += 1;
        declaration_consumers +=
            usize::from(fence_declarations && is_declaration_edge(&entry.import_type));
        if entry.depth == 1 {
            direct_consumers.push(entry);
        } else {
            transitive_consumers.push(entry);
        }
    }
    direct_consumers.sort_by(|a: &ImpactEntry, b| a.file.cmp(&b.file));
    transitive_consumers
        .sort_by(|a: &ImpactEntry, b| a.depth.cmp(&b.depth).then_with(|| a.file.cmp(&b.file)));
    ReverseWalk {
        direct_consumers,
        transitive_consumers,
        max_depth,
        declaration_consumers,
        depth_histogram,
    }
}

/// Build a reverse dependency map from the snapshot edges.
///
/// Maps each file to a list of (importer, import_type) pairs.
fn build_reverse_dependency_map(
    snapshot: &Snapshot,
    extra_edges: &[CrossBoundaryEdge],
) -> HashMap<String, Vec<(String, String)>> {
    let mut map: HashMap<String, Vec<(String, String)>> = HashMap::new();

    for edge in &snapshot.edges {
        let from = normalize_path(&edge.from);
        let to = normalize_path(&edge.to);
        let label = edge.label.clone();

        map.entry(to).or_default().push((from, label));
    }

    for edge in extra_edges {
        if edge.external_boundary {
            continue;
        }
        let from = normalize_path(&edge.from_file);
        let to = normalize_path(&edge.to_file);
        if from.is_empty() || to.is_empty() || from == to {
            continue;
        }
        let entry = map.entry(to).or_default();
        let pair = (from, edge.kind.clone());
        if !entry.contains(&pair) {
            entry.push(pair);
        }
    }

    if let Some(graph) = snapshot.symbol_graph.as_ref() {
        for resolved in graph.resolved_blast_edges() {
            let from = normalize_path(&resolved.consumer_file);
            let to = normalize_path(&resolved.target_file);
            if from.is_empty() || to.is_empty() || from == to {
                continue;
            }
            let entry = map.entry(to).or_default();
            let pair = (from, resolved.kind.witness_label().to_string());
            if !entry.contains(&pair) {
                entry.push(pair);
            }
        }
    }

    map
}

/// Normalize a file path for consistent matching.
///
/// Handles:
/// - Relative vs absolute paths
/// - index.ts/index.tsx variants
/// - Trailing slashes
fn normalize_path(path: &str) -> String {
    let mut p = path.to_string();

    // Remove leading ./ or /
    p = p.trim_start_matches("./").to_string();

    // Handle index variants
    if p.ends_with("/index.ts") || p.ends_with("/index.tsx") || p.ends_with("/index.js") {
        // Also store the folder path variant
        return p;
    }

    p
}

/// Why an impact target does not resolve to exactly one indexed file.
///
/// Returned instead of a `0 consumers` result: an empty blast radius for a
/// file the snapshot never saw is a wrong answer, not an absent one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ImpactTargetError {
    /// No indexed file matches; `suggestions` are the nearest indexed paths.
    NotInSnapshot {
        target: String,
        suggestions: Vec<String>,
    },
    /// A partial path matches several indexed files.
    Ambiguous {
        target: String,
        candidates: Vec<String>,
    },
    /// Indexed, but no longer present in the live workspace.
    MissingOnDisk { target: String, resolved: String },
}

impl ImpactTargetError {
    /// Paths worth offering the caller next.
    pub fn candidates(&self) -> &[String] {
        match self {
            Self::NotInSnapshot { suggestions, .. } => suggestions,
            Self::Ambiguous { candidates, .. } => candidates,
            Self::MissingOnDisk { .. } => &[],
        }
    }
}

impl std::fmt::Display for ImpactTargetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            // Wording pinned by e2e (`impact_file_not_found`).
            Self::NotInSnapshot { target, .. } => write!(f, "File not found in snapshot: {target}"),
            Self::Ambiguous { target, candidates } => write!(
                f,
                "impact target '{target}' matches {} indexed files; pass the full repository-relative path",
                candidates.len()
            ),
            Self::MissingOnDisk { target, resolved } => write!(
                f,
                "impact target '{target}' ({resolved}) is indexed but no longer exists on disk; run `loct scan` to refresh the snapshot"
            ),
        }
    }
}

impl std::error::Error for ImpactTargetError {}

/// Resolve `target` to exactly one indexed snapshot path.
///
/// Accepts an exact repository-relative path (after `./`, backslash and
/// snapshot-root normalisation) or a unique segment-bounded suffix
/// (`impact.rs` matches `src/impact.rs`, never `src/not_impact.rs`).
pub fn resolve_impact_target(
    snapshot: &Snapshot,
    target: &str,
) -> Result<String, ImpactTargetError> {
    let normalized = normalize_path(&snapshot.normalize_path(target))
        .trim_end_matches('/')
        .to_string();
    if snapshot
        .files
        .iter()
        .any(|file| normalize_path(&file.path) == normalized)
    {
        return Ok(normalized);
    }
    let suffix = format!("/{normalized}");
    let mut matches: Vec<String> = snapshot
        .files
        .iter()
        .map(|file| normalize_path(&file.path))
        .filter(|path| !normalized.is_empty() && path.ends_with(&suffix))
        .collect();
    matches.sort();
    matches.dedup();
    match matches.len() {
        1 => Ok(matches.remove(0)),
        0 => Err(ImpactTargetError::NotInSnapshot {
            target: target.to_string(),
            suggestions: nearest_indexed_paths(snapshot, &normalized, 5),
        }),
        _ => {
            matches.truncate(10);
            Err(ImpactTargetError::Ambiguous {
                target: target.to_string(),
                candidates: matches,
            })
        }
    }
}

/// Live-workspace resolution: [`resolve_impact_target`] plus proof that the
/// resolved file still exists under one of the snapshot roots (or `root`
/// when the snapshot records none).
pub fn resolve_live_impact_target(
    snapshot: &Snapshot,
    root: &std::path::Path,
    target: &str,
) -> Result<String, ImpactTargetError> {
    let resolved = resolve_impact_target(snapshot, target)?;
    let mut roots: Vec<std::path::PathBuf> = snapshot
        .metadata
        .roots
        .iter()
        .map(std::path::PathBuf::from)
        .collect();
    if roots.is_empty() {
        roots.push(root.to_path_buf());
    }
    if roots.iter().any(|base| base.join(&resolved).is_file()) {
        Ok(resolved)
    } else {
        Err(ImpactTargetError::MissingOnDisk {
            target: target.to_string(),
            resolved,
        })
    }
}

/// Nearest indexed paths by file name: exact name first, then names that
/// contain the target stem, then small edit distances.
fn nearest_indexed_paths(snapshot: &Snapshot, target: &str, limit: usize) -> Vec<String> {
    let name = target.rsplit('/').next().unwrap_or(target);
    if name.is_empty() {
        return Vec::new();
    }
    let stem = name.split('.').next().unwrap_or(name);
    let mut scored: Vec<(usize, String)> = snapshot
        .files
        .iter()
        .filter_map(|file| {
            let path = normalize_path(&file.path);
            let file_name = path.rsplit('/').next().unwrap_or(&path).to_string();
            let score = if file_name == name {
                0
            } else if !stem.is_empty() && file_name.contains(stem) {
                1
            } else {
                let distance = bounded_edit_distance(&file_name, name, 3)?;
                1 + distance
            };
            Some((score, path))
        })
        .collect();
    scored.sort();
    scored.dedup_by(|a, b| a.1 == b.1);
    scored
        .into_iter()
        .take(limit)
        .map(|(_, path)| path)
        .collect()
}

/// Levenshtein distance, `None` when it exceeds `max`.
fn bounded_edit_distance(a: &str, b: &str, max: usize) -> Option<usize> {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.len().abs_diff(b.len()) > max {
        return None;
    }
    let mut previous: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut current = vec![i + 1; b.len() + 1];
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            current[j + 1] = (previous[j + 1] + 1)
                .min(current[j] + 1)
                .min(previous[j] + cost);
        }
        previous = current;
    }
    let distance = previous[b.len()];
    (distance <= max).then_some(distance)
}

/// Format impact result as human-readable text
pub fn format_impact_text(result: &ImpactResult) -> String {
    let mut output = String::new();

    output.push_str(&format!("Impact analysis for: {}\n", result.target));
    if result.target_ignored {
        output.push_str(
            "[ignored: .loctignore] Target is normally excluded from the index; consumer edges may be undercounted.\n",
        );
    }
    output.push('\n');

    if result.total_affected == 0 {
        if result.target_ignored {
            output.push_str(
                "[UNPROVEN] Target is `.loctignore`-excluded, so consumer edges may be missing entirely from the index.\n",
            );
        }
        if result.coverage.is_complete() {
            output.push_str(
                "[OK] No consumers found; graph coverage is proven complete for removal-relevant surfaces.\n",
            );
        } else {
            output.push_str(&format!(
                "[UNPROVEN] No consumers found in the indexed import graph — {}.\n",
                COVERAGE_INCOMPLETE_DIAGNOSTIC
            ));
            output.push_str(&format!(
                "  Unaccounted surfaces: {}.\n",
                result.coverage.gaps().join(", ")
            ));
            output.push_str(
                "  Verify with an independent oracle (manifests, Make/workflow targets, tests, framework dispatch) before removing.\n",
            );
        }
        return output;
    }

    // Direct consumers
    if !result.direct_consumers.is_empty() {
        output.push_str(&format!(
            "Direct consumers ({} files):\n",
            result.direct_consumers.len()
        ));
        for entry in &result.direct_consumers {
            output.push_str(&format!("  {} ({})\n", entry.file, entry.import_type));
        }
        output.push('\n');
    }

    // Transitive consumers
    if !result.transitive_consumers.is_empty() {
        output.push_str(&format!(
            "Transitive impact ({} files):\n",
            result.transitive_consumers.len()
        ));

        // Group by depth for better readability
        let mut by_depth: HashMap<usize, Vec<&ImpactEntry>> = HashMap::new();
        for entry in &result.transitive_consumers {
            by_depth.entry(entry.depth).or_default().push(entry);
        }

        let mut depths: Vec<usize> = by_depth.keys().copied().collect();
        depths.sort();

        for depth in depths {
            if let Some(entries) = by_depth.get(&depth) {
                for entry in entries {
                    output.push_str(&format!(
                        "  [depth {}] {} ({})\n",
                        entry.depth, entry.file, entry.import_type
                    ));
                }
            }
        }
        output.push('\n');
    }

    output.push_str(&format_propagation_line(&result.propagation));

    output.push_str(&format!(
        "[!] Removing this file would affect {} files (max depth: {})\n",
        result.total_affected, result.max_depth
    ));

    output
}

/// One line naming what the reverse walk fenced, so a reader can tell a
/// usage radius from crate saturation. Empty when nothing was fenced.
pub fn format_propagation_line(propagation: &ImpactPropagation) -> String {
    let histogram = propagation
        .depth_histogram
        .iter()
        .enumerate()
        .map(|(idx, count)| format!("d{}={}", idx + 1, count))
        .collect::<Vec<_>>()
        .join(", ");
    if propagation.declaration_consumers == 0 {
        if histogram.is_empty() {
            return String::new();
        }
        return format!("Propagation: depth histogram {histogram}\n");
    }
    format!(
        "Propagation: {} declaration consumer(s) (`mod`) listed, not expanded; an unrestricted walk would report {} files; depth histogram {}\n",
        propagation.declaration_consumers, propagation.unrestricted_reach, histogram
    )
}

// ===========================================================================
// Deep impact — symbol-level, multi-hop, with witness paths
// ===========================================================================
//
// `analyze_impact` answers "which FILES break". `deep_impact` answers "which
// SYMBOLS reach this symbol, and by which chain":
//
//   src/hooks/useCreate.ts::useCreate -> src/lib/mlx-image.ts::generate
//     -[tauri_command mlx_generate]-> src-tauri/src/media_cmds.rs::mlx_generate
//
// The graph is assembled from what the snapshot already knows, never from a
// second scan:
//
// * definitions   — `exports` + `local_symbols` (+ `impl_methods` for `Type::method`);
// * who pulls what — `imports[].symbols` (with the raw `use` path as fallback
//   for Rust single-symbol imports, whose `symbols` list comes back empty);
// * use sites     — `symbol_usages` lines, attributed to the nearest preceding
//   definition (definition ranges are not indexed, so every such hop is a
//   heuristic and is labelled as one);
// * facades       — `reexports` (`pub use`, `export *`, barrels) are walked
//   *through*: a consumer is reached only when it names the symbol, its alias
//   or a glob, never merely because it imports the facade (no sibling spill);
// * generated files — never listed, traversed through when they re-declare the name;
// * boundaries    — caller-supplied [`CrossBoundaryEdge`]s plus the Tauri
//   command bridges and dispatch edges already in the snapshot;
// * C-family      — `SymbolGraph` blast-radius edges when the graph is present.
//
// Everything is local, deterministic and offline.

use std::collections::BTreeMap;

use crate::types::{FileAnalysis, ImportEntry, ReexportKind, Visibility};

/// Pseudo-symbol for a hop whose enclosing definition could not be proven
/// (the file names the symbol but no definition encloses a use site).
pub const MODULE_SCOPE_SYMBOL: &str = "<module>";
/// Default traversal depth for `--symbol` when `--depth` is not given.
pub const DEEP_IMPACT_DEFAULT_DEPTH: usize = 8;
/// Default number of witness paths printed per partition.
pub const DEEP_IMPACT_DEFAULT_LIMIT: usize = 20;
/// Hard bound on reached symbols — keeps a pathological hub linear.
const DEEP_IMPACT_MAX_REACHED: usize = 50_000;
/// Text budget for the rendered report (the shared soft cap is 32 KiB).
const DEEP_IMPACT_TEXT_BUDGET: usize = 30_000;

/// A symbol in a file: one node of the witness graph.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SymbolRef {
    /// Repository-relative path.
    pub file: String,
    /// Display name; `Type::method` when the owning type is known.
    pub symbol: String,
}

impl SymbolRef {
    pub fn new(file: impl Into<String>, symbol: impl Into<String>) -> Self {
        Self {
            file: file.into(),
            symbol: symbol.into(),
        }
    }

    /// Last `::` segment: the spelling that appears at use sites.
    pub fn bare_name(&self) -> &str {
        self.symbol
            .rsplit("::")
            .next()
            .unwrap_or(self.symbol.as_str())
    }

    /// Owning type of a `Type::method` symbol.
    pub fn qualifier(&self) -> Option<&str> {
        self.symbol
            .rsplit_once("::")
            .map(|(qualifier, _)| qualifier)
    }
}

/// One hop across a language or process boundary that the import graph cannot
/// see: Tauri command, UniFFI binding, XPC, HTTP / SSE / WebSocket call, DTO
/// shared between services.
///
/// Direction is *consumer → provider*: `from_*` is the side that calls,
/// `to_*` the side that serves. `deep_impact` walks the edge backwards, from
/// the provider to the caller. Band 4's extractors produce these; the type
/// lives here so impact can be exercised without them.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct CrossBoundaryEdge {
    /// Edge family, snake_case (`tauri_command`, `uniffi`, `http_route`, ...).
    pub kind: String,
    /// Command, route or binding name; empty when the kind says it all.
    #[serde(default)]
    pub label: String,
    pub from_file: String,
    /// Calling symbol when the extractor knows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_symbol: Option<String>,
    /// Call-site line, used to find the enclosing symbol when `from_symbol`
    /// is absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_line: Option<usize>,
    pub to_file: String,
    /// Serving symbol (bare name or `Type::method`).
    pub to_symbol: String,
    /// Generated file the call physically goes through. It is never printed
    /// as a hop: the edge already connects hand-written caller to source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transparent_via: Option<String>,
    /// True when the far side lives outside the repository.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub external_boundary: bool,
}

/// One node of a witness path, consumer first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WitnessHop {
    pub file: String,
    pub symbol: String,
    /// How this hop reaches the *next* one. `None` on the last hop (the target).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub external_boundary: bool,
}

/// Shortest chain from a reaching symbol to the target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WitnessPath {
    /// Edges between the reaching symbol and the target.
    pub depth: usize,
    /// Consumer first, target last.
    pub hops: Vec<WitnessHop>,
    /// True when a hop attributes a use site to the nearest preceding
    /// definition instead of a proven enclosing range.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub heuristic: bool,
}

impl WitnessPath {
    /// `A::f -> B::g -[tauri_command run]-> C::h`
    pub fn render(&self) -> String {
        let mut out = String::new();
        for (index, hop) in self.hops.iter().enumerate() {
            if index > 0 {
                out.push(' ');
            }
            out.push_str(&hop.file);
            out.push_str("::");
            out.push_str(&hop.symbol);
            if let Some(via) = hop.via.as_deref() {
                match via {
                    "" | "use" | "import" | "call" => out.push_str(" ->"),
                    other => {
                        out.push_str(" -[");
                        out.push_str(other);
                        out.push_str("]->");
                    }
                }
            }
        }
        out
    }
}

/// Options for [`deep_impact`].
#[derive(Debug, Clone)]
pub struct DeepImpactOptions {
    /// Maximum hops from the target.
    pub max_depth: usize,
    /// Reverse-reacher presentation: production and test reachers are
    /// reported under separate keys / headings.
    pub reverse: bool,
    /// Print test-file reachers (they are always counted).
    pub include_tests: bool,
    /// Witness paths per partition; `None` prints every path.
    pub limit: Option<usize>,
}

impl Default for DeepImpactOptions {
    fn default() -> Self {
        Self {
            max_depth: DEEP_IMPACT_DEFAULT_DEPTH,
            reverse: false,
            include_tests: false,
            limit: Some(DEEP_IMPACT_DEFAULT_LIMIT),
        }
    }
}

/// Result of [`deep_impact`]. Same shape in both modes; `mode` only changes
/// how [`format_deep_impact_text`] headlines it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeepImpactResult {
    /// The symbol(s) that were walked back from (several when a bare name is
    /// defined more than once in the file).
    pub targets: Vec<SymbolRef>,
    /// `blast_radius` or `reverse`.
    pub mode: String,
    pub max_depth: usize,
    /// Symbols reached, excluding the targets.
    pub total_reached: usize,
    /// Reached symbols per depth; index 0 is depth 1.
    pub depth_histogram: Vec<usize>,
    /// Production witness paths shown (leaf reachers: entry points whose path
    /// already contains every intermediate hop).
    pub prod_reachers: Vec<WitnessPath>,
    /// Test witness paths shown; empty unless `include_tests`.
    pub test_reachers: Vec<WitnessPath>,
    /// Production leaf reachers in total, shown or not.
    pub prod_total: usize,
    /// Test leaf reachers in total, shown or not.
    pub test_total: usize,
    /// Production paths cut by `limit`.
    pub prod_omitted: usize,
    /// Test paths cut by `limit`, or all of them when tests are hidden.
    pub test_omitted: usize,
    /// Leaf reachers that stopped at the depth limit rather than at an entry point.
    pub frontier: usize,
    /// True when the node bound cut the walk short.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    /// Caveats the reader needs next to the paths.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

/// Why a deep-impact target could not be resolved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DeepImpactError {
    /// The file defines nothing by that name. Answering with zero reachers
    /// would be a wrong answer, not an absent one.
    SymbolNotDefined {
        file: String,
        symbol: String,
        defined: Vec<String>,
    },
}

impl std::fmt::Display for DeepImpactError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SymbolNotDefined {
                file,
                symbol,
                defined,
            } => {
                write!(f, "symbol '{symbol}' is not defined in '{file}'")?;
                if !defined.is_empty() {
                    write!(f, "; defined there: {}", defined.join(", "))?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for DeepImpactError {}

/// snake_case label for a `Debug`-printable enum variant, without payload.
fn snake_label(debug: &str) -> String {
    let mut out = String::new();
    for (index, ch) in debug
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric())
        .enumerate()
    {
        if ch.is_ascii_uppercase() {
            if index > 0 {
                out.push('_');
            }
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

/// Cross-boundary edges the snapshot already carries: Tauri command bridges
/// (frontend `invoke` → `#[tauri::command]` handler) and Layer-3 dispatch
/// edges. Band 4's extractors add UniFFI / XPC / HTTP edges on top; callers
/// pass those to [`deep_impact`] explicitly.
pub fn bridge_edges_from_snapshot(snapshot: &Snapshot) -> Vec<CrossBoundaryEdge> {
    let by_path: HashMap<String, &FileAnalysis> = snapshot
        .files
        .iter()
        .map(|file| (normalize_path(&file.path), file))
        .collect();
    let mut out: Vec<CrossBoundaryEdge> = Vec::new();
    for bridge in &snapshot.command_bridges {
        let Some((handler_file, _handler_line)) = bridge.backend_handler.as_ref() else {
            continue;
        };
        let to_file = normalize_path(handler_file);
        let to_symbol = by_path
            .get(&to_file)
            .and_then(|file| {
                file.command_handlers.iter().find(|handler| {
                    handler.name == bridge.name
                        || handler.exposed_name.as_deref() == Some(bridge.name.as_str())
                })
            })
            .map(|handler| handler.name.clone())
            .unwrap_or_else(|| bridge.name.clone());
        for (call_file, call_line) in &bridge.frontend_calls {
            out.push(CrossBoundaryEdge {
                kind: "tauri_command".to_string(),
                label: bridge.name.clone(),
                from_file: normalize_path(call_file),
                from_symbol: None,
                from_line: Some(*call_line),
                to_file: to_file.clone(),
                to_symbol: to_symbol.clone(),
                transparent_via: None,
                external_boundary: false,
            });
        }
    }
    if let Some(facts) = snapshot.semantic_facts.as_ref() {
        for edge in &facts.dispatch_edges {
            let Some(handler_file) = edge.handler_file.as_ref() else {
                continue;
            };
            out.push(CrossBoundaryEdge {
                kind: snake_label(&format!("{:?}", edge.dispatch_kind)),
                label: edge.handler_symbol.clone(),
                from_file: normalize_path(&edge.from_file),
                from_symbol: None,
                from_line: Some(edge.from_line as usize),
                to_file: normalize_path(handler_file),
                to_symbol: edge.handler_symbol.clone(),
                transparent_via: None,
                external_boundary: false,
            });
        }
    }
    out.sort();
    out.dedup();
    out
}

// --- indexes ----------------------------------------------------------------

struct DefSite {
    name: String,
    display: String,
    line: Option<usize>,
    kind: String,
    exported: bool,
}

impl DefSite {
    /// Definitions that can own a use site. Local variables and constants
    /// would otherwise steal attribution from the function that contains them.
    fn is_enclosable(&self) -> bool {
        self.exported
            || matches!(
                self.kind.as_str(),
                "function"
                    | "fn"
                    | "method"
                    | "class"
                    | "struct"
                    | "enum"
                    | "trait"
                    | "impl"
                    | "interface"
                    | "def"
                    | "async_function"
                    | "module"
            )
    }
}

struct FileIndex<'a> {
    analysis: &'a FileAnalysis,
    defs: Vec<DefSite>,
    /// name -> sorted, deduplicated use-site lines.
    usages: HashMap<String, Vec<usize>>,
    /// `(line, index into defs)` of enclosing candidates, sorted by line.
    starts: Vec<(usize, usize)>,
    default_export: Option<String>,
}

/// `Type::method` when `impl_methods` knows the owning type of the method
/// defined at `line`, the bare name otherwise.
fn display_name(analysis: &FileAnalysis, name: &str, line: Option<usize>) -> String {
    let hit = analysis
        .impl_methods
        .iter()
        .find(|m| m.is_definition && m.name == name && m.line.is_some() && m.line == line);
    match hit {
        Some(method) => format!("{}::{}", method.qualifier, name),
        None => name.to_string(),
    }
}

impl<'a> FileIndex<'a> {
    fn new(analysis: &'a FileAnalysis) -> Self {
        let mut defs: Vec<DefSite> = Vec::new();
        let mut seen: HashSet<(String, Option<usize>)> = HashSet::new();
        for export in &analysis.exports {
            if !seen.insert((export.name.clone(), export.line)) {
                continue;
            }
            defs.push(DefSite {
                name: export.name.clone(),
                display: display_name(analysis, &export.name, export.line),
                line: export.line,
                kind: export.kind.clone(),
                exported: true,
            });
        }
        for local in &analysis.local_symbols {
            if local.kind == "import" || !seen.insert((local.name.clone(), local.line)) {
                continue;
            }
            defs.push(DefSite {
                name: local.name.clone(),
                display: display_name(analysis, &local.name, local.line),
                line: local.line,
                kind: local.kind.clone(),
                exported: local.is_exported,
            });
        }
        for method in &analysis.impl_methods {
            if !method.is_definition || !seen.insert((method.name.clone(), method.line)) {
                continue;
            }
            defs.push(DefSite {
                name: method.name.clone(),
                display: format!("{}::{}", method.qualifier, method.name),
                line: method.line,
                kind: "method".to_string(),
                exported: matches!(method.visibility, Visibility::Public),
            });
        }
        let mut usages: HashMap<String, Vec<usize>> = HashMap::new();
        for usage in &analysis.symbol_usages {
            usages
                .entry(usage.name.clone())
                .or_default()
                .push(usage.line);
        }
        for lines in usages.values_mut() {
            lines.sort_unstable();
            lines.dedup();
        }
        let mut starts: Vec<(usize, usize)> = defs
            .iter()
            .enumerate()
            .filter_map(|(index, def)| match def.line {
                Some(line) if def.is_enclosable() => Some((line, index)),
                _ => None,
            })
            .collect();
        starts.sort_unstable();
        let default_export = analysis
            .exports
            .iter()
            .find(|export| export.export_type == "default")
            .map(|export| export.name.clone());
        Self {
            analysis,
            defs,
            usages,
            starts,
            default_export,
        }
    }

    /// Nearest enclosing-candidate definition starting at or before `line`.
    fn enclosing(&self, line: usize) -> Option<&DefSite> {
        let pos = self.starts.partition_point(|(start, _)| *start <= line);
        if pos == 0 {
            return None;
        }
        self.defs.get(self.starts[pos - 1].1)
    }

    fn symbol_line(&self, symbol: &str) -> Option<usize> {
        self.defs
            .iter()
            .find(|def| def.display == symbol || def.name == symbol)
            .and_then(|def| def.line)
    }
}

#[derive(Clone)]
struct ImportedName {
    original: String,
    local: String,
    is_default: bool,
}

fn push_import_part(part: &str, out: &mut Vec<ImportedName>) {
    let part = part.trim().trim_matches(|c| c == '{' || c == '}').trim();
    if part.is_empty() || part == "self" {
        return;
    }
    let (original, local) = match part.split_once(" as ") {
        Some((original, local)) => (original.trim(), local.trim()),
        None => (part, part),
    };
    let original = original.rsplit("::").next().unwrap_or(original);
    if original.is_empty() || original == "self" {
        return;
    }
    out.push(ImportedName {
        original: original.to_string(),
        local: local.to_string(),
        is_default: false,
    });
}

/// Names an import statement brings in, plus whether it is a glob. Rust
/// single-symbol `use a::b::Name;` leaves `symbols` empty, so the raw path is
/// the fallback (`use a::{B, C as D}` and `use a::*` included).
fn imported_names(import: &ImportEntry) -> (Vec<ImportedName>, bool) {
    let mut names: Vec<ImportedName> = Vec::new();
    let mut glob = false;
    for symbol in &import.symbols {
        if symbol.name == "*" {
            glob = true;
            continue;
        }
        names.push(ImportedName {
            original: symbol.name.clone(),
            local: symbol.alias.clone().unwrap_or_else(|| symbol.name.clone()),
            is_default: symbol.is_default,
        });
    }
    if names.is_empty() && !glob {
        let raw = if import.raw_path.is_empty() {
            import.source_raw.as_str()
        } else {
            import.raw_path.as_str()
        };
        let tail = raw.trim().trim_end_matches(';').trim();
        if tail.ends_with('*') {
            glob = true;
        } else if let Some(open) = tail.find('{') {
            for part in tail[open + 1..].split(',') {
                push_import_part(part, &mut names);
            }
        } else {
            push_import_part(tail, &mut names);
        }
    }
    (names, glob)
}

struct ImporterRec {
    importer: String,
    names: Vec<ImportedName>,
    glob: bool,
    line: Option<usize>,
}

struct FacadeRec {
    facade: String,
    star: bool,
    /// `(original, exported)` for named re-exports.
    pairs: Vec<(String, String)>,
}

struct ConsumerHop {
    node: SymbolRef,
    via: String,
    heuristic: bool,
    external: bool,
}

struct DeepGraph<'a> {
    files: BTreeMap<String, FileIndex<'a>>,
    /// target file -> files that import it.
    importers: HashMap<String, Vec<ImporterRec>>,
    /// source file -> files that re-export from it.
    facades: HashMap<String, Vec<FacadeRec>>,
    /// provider file -> boundary edges that end there.
    boundary: HashMap<String, Vec<&'a CrossBoundaryEdge>>,
    /// `(target file, target name)` -> C-family consumers.
    c_family: HashMap<(String, String), Vec<(SymbolRef, String)>>,
}

impl<'a> DeepGraph<'a> {
    fn build(snapshot: &'a Snapshot, edges: &'a [CrossBoundaryEdge]) -> Self {
        let mut files: BTreeMap<String, FileIndex<'a>> = BTreeMap::new();
        for file in &snapshot.files {
            files.insert(normalize_path(&file.path), FileIndex::new(file));
        }
        let mut importers: HashMap<String, Vec<ImporterRec>> = HashMap::new();
        let mut facades: HashMap<String, Vec<FacadeRec>> = HashMap::new();
        for file in &snapshot.files {
            let importer = normalize_path(&file.path);
            for import in &file.imports {
                if import.is_mod_declaration {
                    continue;
                }
                let Some(resolved) = import.resolved_path.as_deref() else {
                    continue;
                };
                let target = normalize_path(resolved);
                if target == importer {
                    continue;
                }
                let (names, glob) = imported_names(import);
                importers.entry(target).or_default().push(ImporterRec {
                    importer: importer.clone(),
                    names,
                    glob,
                    line: import.line,
                });
            }
            for reexport in &file.reexports {
                let Some(resolved) = reexport.resolved.as_deref() else {
                    continue;
                };
                let (star, pairs) = match &reexport.kind {
                    ReexportKind::Star => (true, Vec::new()),
                    ReexportKind::Named(pairs) => (false, pairs.clone()),
                };
                facades
                    .entry(normalize_path(resolved))
                    .or_default()
                    .push(FacadeRec {
                        facade: importer.clone(),
                        star,
                        pairs,
                    });
            }
        }
        // File-level edges with no import record behind them (shell `call`
        // edges, framework wiring). They carry no names, so they only count
        // when the importer also uses the symbol's name.
        let mut have: HashSet<(String, String)> = HashSet::new();
        for (target, recs) in &importers {
            for rec in recs {
                have.insert((rec.importer.clone(), target.clone()));
            }
        }
        for edge in &snapshot.edges {
            if is_declaration_edge(&edge.label) || edge.is_implicit_symbol() {
                continue;
            }
            let from = normalize_path(&edge.from);
            let to = normalize_path(&edge.to);
            if from == to || !have.insert((from.clone(), to.clone())) {
                continue;
            }
            importers.entry(to).or_default().push(ImporterRec {
                importer: from,
                names: Vec::new(),
                glob: true,
                line: None,
            });
        }
        let mut boundary: HashMap<String, Vec<&'a CrossBoundaryEdge>> = HashMap::new();
        for edge in edges {
            boundary
                .entry(normalize_path(&edge.to_file))
                .or_default()
                .push(edge);
        }
        let mut c_family: HashMap<(String, String), Vec<(SymbolRef, String)>> = HashMap::new();
        if let Some(graph) = snapshot.symbol_graph.as_ref() {
            for resolved in graph.resolved_blast_edges() {
                c_family
                    .entry((
                        normalize_path(&resolved.target_file),
                        resolved.target_name.clone(),
                    ))
                    .or_default()
                    .push((
                        SymbolRef::new(
                            normalize_path(&resolved.consumer_file),
                            resolved.consumer_name.clone(),
                        ),
                        resolved.kind.witness_label().to_string(),
                    ));
            }
        }
        Self {
            files,
            importers,
            facades,
            boundary,
            c_family,
        }
    }

    fn file_is_test(&self, file: &str) -> bool {
        self.files
            .get(file)
            .is_some_and(|index| index.analysis.is_test)
            || crate::analyzer::classify::is_test_file(file)
    }

    fn symbol_is_in_rust_test_block(
        &self,
        roots: &[String],
        cache: &mut HashMap<String, Vec<(usize, usize)>>,
        file: &str,
        symbol: &str,
    ) -> bool {
        if !file.ends_with(".rs") || symbol == MODULE_SCOPE_SYMBOL {
            return false;
        }
        let Some(def_line) = self
            .files
            .get(file)
            .and_then(|index| index.symbol_line(symbol))
        else {
            return false;
        };
        let spans = cache.entry(file.to_string()).or_insert_with(|| {
            let mut found = None;
            for root in roots {
                let candidate = Path::new(root).join(file);
                if candidate.is_file()
                    && let Ok(src) = std::fs::read_to_string(&candidate)
                {
                    found = Some(src);
                    break;
                }
            }
            if found.is_none() && Path::new(file).is_file() {
                found = std::fs::read_to_string(file).ok();
            }
            found
                .map(|src| crate::semantic::rust::collect_rust_test_line_ranges(&src))
                .unwrap_or_default()
        });
        spans
            .iter()
            .any(|(start, end)| def_line >= *start && def_line <= *end)
    }

    /// Symbols that stand for `node` under another name: facade re-exports
    /// (`pub use`, `export *`, barrels) and generated files that re-declare it.
    fn direct_aliases(&self, node: &SymbolRef) -> Vec<SymbolRef> {
        let bare = node.bare_name();
        let mut out: Vec<SymbolRef> = Vec::new();
        if let Some(recs) = self.facades.get(&node.file) {
            for rec in recs {
                if rec.star {
                    out.push(SymbolRef::new(rec.facade.clone(), node.symbol.clone()));
                } else {
                    for (original, exported) in &rec.pairs {
                        if original == bare {
                            out.push(SymbolRef::new(rec.facade.clone(), exported.clone()));
                        }
                    }
                }
            }
        }
        if let Some(recs) = self.importers.get(&node.file) {
            for rec in recs {
                let Some(index) = self.files.get(&rec.importer) else {
                    continue;
                };
                if index.analysis.is_generated && index.defs.iter().any(|def| def.name == bare) {
                    out.push(SymbolRef::new(rec.importer.clone(), bare.to_string()));
                }
            }
        }
        out
    }

    /// `node` plus every alias reachable from it, `node` first.
    fn alias_closure(&self, node: &SymbolRef) -> Vec<SymbolRef> {
        let mut out = vec![node.clone()];
        let mut seen: HashSet<SymbolRef> = HashSet::new();
        seen.insert(node.clone());
        let mut cursor = 0;
        while cursor < out.len() && out.len() < 64 {
            let current = out[cursor].clone();
            cursor += 1;
            for alias in self.direct_aliases(&current) {
                if seen.insert(alias.clone()) {
                    out.push(alias);
                }
            }
        }
        out
    }

    /// Everything one hop away that depends on `node`.
    fn consumers(&self, node: &SymbolRef) -> Vec<ConsumerHop> {
        let mut out: Vec<ConsumerHop> = Vec::new();
        if node.symbol == MODULE_SCOPE_SYMBOL {
            return out;
        }
        for (position, alias) in self.alias_closure(node).iter().enumerate() {
            if position == 0 {
                self.in_file_consumers(alias, &mut out);
            }
            self.importer_consumers(alias, &mut out);
            self.boundary_consumers(alias, &mut out);
            self.c_family_consumers(alias, &mut out);
        }
        out
    }

    fn in_file_consumers(&self, node: &SymbolRef, out: &mut Vec<ConsumerHop>) {
        let Some(index) = self.files.get(&node.file) else {
            return;
        };
        let bare = node.bare_name();
        let Some(lines) = index.usages.get(bare) else {
            return;
        };
        for &line in lines {
            let Some(def) = index.enclosing(line) else {
                continue;
            };
            if def.name == bare || def.display == node.symbol {
                continue;
            }
            out.push(ConsumerHop {
                node: SymbolRef::new(node.file.clone(), def.display.clone()),
                via: "call".to_string(),
                heuristic: true,
                external: false,
            });
        }
    }

    fn importer_consumers(&self, node: &SymbolRef, out: &mut Vec<ConsumerHop>) {
        let Some(recs) = self.importers.get(&node.file) else {
            return;
        };
        let bare = node.bare_name();
        let is_method = node.symbol.contains("::");
        let qualifier = node.qualifier();
        let facade_importers = self.facades.get(&node.file);
        let default_name = self
            .files
            .get(&node.file)
            .and_then(|index| index.default_export.as_deref());
        for rec in recs {
            if rec.importer == node.file {
                continue;
            }
            // A facade's own `pub use` line is a re-export, not a use.
            if facade_importers
                .is_some_and(|facades| facades.iter().any(|f| f.facade == rec.importer))
            {
                continue;
            }
            let Some(index) = self.files.get(&rec.importer) else {
                continue;
            };
            if index.analysis.is_generated {
                continue;
            }
            let mut locals: Vec<String> = Vec::new();
            let mut explicit = false;
            if is_method {
                // Methods are reached through their type; use evidence of the
                // method name in the importer is what proves the edge.
                locals.push(bare.to_string());
                explicit = rec
                    .names
                    .iter()
                    .any(|name| Some(name.original.as_str()) == qualifier);
            } else {
                for name in &rec.names {
                    if name.original == bare || (name.is_default && default_name == Some(bare)) {
                        locals.push(name.local.clone());
                        explicit = true;
                    }
                }
                if locals.is_empty() && (rec.glob || rec.names.is_empty()) {
                    locals.push(bare.to_string());
                }
            }
            if locals.is_empty() {
                continue;
            }
            let mut found = false;
            for local in &locals {
                let Some(lines) = index.usages.get(local.as_str()) else {
                    continue;
                };
                for &line in lines {
                    if rec.line == Some(line) {
                        continue;
                    }
                    let Some(def) = index.enclosing(line) else {
                        continue;
                    };
                    found = true;
                    out.push(ConsumerHop {
                        node: SymbolRef::new(rec.importer.clone(), def.display.clone()),
                        via: "use".to_string(),
                        heuristic: true,
                        external: false,
                    });
                }
            }
            if !found && explicit && !is_method {
                out.push(ConsumerHop {
                    node: SymbolRef::new(rec.importer.clone(), MODULE_SCOPE_SYMBOL),
                    via: "import".to_string(),
                    heuristic: true,
                    external: false,
                });
            }
        }
    }

    fn boundary_consumers(&self, node: &SymbolRef, out: &mut Vec<ConsumerHop>) {
        let Some(edges) = self.boundary.get(&node.file) else {
            return;
        };
        let bare = node.bare_name();
        for edge in edges {
            if edge.to_symbol != bare && edge.to_symbol != node.symbol {
                continue;
            }
            let from_file = normalize_path(&edge.from_file);
            let from_index = self.files.get(&from_file);
            // Never list a generated file; the edge connects the hand-written
            // caller directly to the source definition.
            if from_index.is_some_and(|index| index.analysis.is_generated) {
                continue;
            }
            let from_symbol = edge
                .from_symbol
                .clone()
                .or_else(|| {
                    edge.from_line
                        .and_then(|line| from_index.and_then(|index| index.enclosing(line)))
                        .map(|def| def.display.clone())
                })
                .unwrap_or_else(|| MODULE_SCOPE_SYMBOL.to_string());
            let mut via = if edge.label.is_empty() {
                edge.kind.clone()
            } else {
                format!("{} {}", edge.kind, edge.label)
            };
            if edge.external_boundary {
                via.push_str(" | EXTERNAL_BOUNDARY");
            }
            out.push(ConsumerHop {
                node: SymbolRef::new(from_file, from_symbol),
                via,
                heuristic: edge.from_symbol.is_none(),
                external: edge.external_boundary,
            });
        }
    }

    fn c_family_consumers(&self, node: &SymbolRef, out: &mut Vec<ConsumerHop>) {
        let key = (node.file.clone(), node.bare_name().to_string());
        if let Some(list) = self.c_family.get(&key) {
            for (consumer, kind) in list {
                out.push(ConsumerHop {
                    node: consumer.clone(),
                    via: kind.clone(),
                    heuristic: false,
                    external: false,
                });
            }
        }
    }
}

struct ReachInfo {
    parent: Option<SymbolRef>,
    via: String,
    depth: usize,
    heuristic: bool,
    external: bool,
}

/// Resolve `symbol` (`name` or `Type::name`) to the definitions it names in `file`.
fn resolve_deep_targets(
    index: &FileIndex<'_>,
    file: &str,
    symbol: &str,
) -> Result<Vec<SymbolRef>, DeepImpactError> {
    let (qualifier, bare) = match symbol.rsplit_once("::") {
        Some((qualifier, bare)) => (Some(qualifier), bare),
        None => (None, symbol),
    };
    let mut named: Vec<&DefSite> = index.defs.iter().filter(|def| def.name == bare).collect();
    if let Some(qualifier) = qualifier {
        let qualified = format!("{qualifier}::{bare}");
        let narrowed: Vec<&DefSite> = named
            .iter()
            .copied()
            .filter(|def| {
                def.display == qualified || def.display.ends_with(&format!("::{qualified}"))
            })
            .collect();
        if !narrowed.is_empty() {
            named = narrowed;
        }
    }
    let mut targets: Vec<SymbolRef> = named
        .iter()
        .map(|def| SymbolRef::new(file.to_string(), def.display.clone()))
        .collect();
    targets.sort();
    targets.dedup();
    if targets.is_empty() {
        let mut defined: Vec<String> = index
            .defs
            .iter()
            .filter(|def| def.exported)
            .map(|def| def.display.clone())
            .collect();
        if defined.is_empty() {
            defined = index.defs.iter().map(|def| def.display.clone()).collect();
        }
        defined.sort();
        defined.dedup();
        defined.truncate(12);
        return Err(DeepImpactError::SymbolNotDefined {
            file: file.to_string(),
            symbol: symbol.to_string(),
            defined,
        });
    }
    Ok(targets)
}

fn witness_for(node: &SymbolRef, reached: &HashMap<SymbolRef, ReachInfo>) -> WitnessPath {
    let mut hops: Vec<WitnessHop> = Vec::new();
    let mut heuristic = false;
    let mut cursor = Some(node.clone());
    while let Some(current) = cursor {
        let info = reached.get(&current);
        let next = info.and_then(|reach| reach.parent.clone());
        if let Some(reach) = info {
            heuristic |= reach.heuristic;
        }
        let via = if next.is_some() {
            info.map(|reach| reach.via.clone())
                .filter(|via| !via.is_empty())
        } else {
            None
        };
        hops.push(WitnessHop {
            file: current.file.clone(),
            symbol: current.symbol.clone(),
            via,
            external_boundary: info.is_some_and(|reach| reach.external),
        });
        cursor = next;
        if hops.len() > 10_000 {
            break;
        }
    }
    WitnessPath {
        depth: hops.len().saturating_sub(1),
        hops,
        heuristic,
    }
}

/// Symbol-level impact of `symbol` defined in `target_file`.
///
/// Breadth-first from the symbol outward, over use sites, imports, facades,
/// boundary edges and (when present) the C-family symbol graph. Every reached
/// symbol keeps its *shortest* path; the report lists leaf reachers (entry
/// points whose path already contains each intermediate hop), grouped by
/// depth, partitioned into production and test, and bounded by
/// [`DeepImpactOptions::limit`]. `boundary_edges` are merged with
/// [`bridge_edges_from_snapshot`].
pub fn deep_impact(
    snapshot: &Snapshot,
    target_file: &str,
    symbol: &str,
    options: &DeepImpactOptions,
    boundary_edges: &[CrossBoundaryEdge],
) -> Result<DeepImpactResult, DeepImpactError> {
    let file = normalize_path(&snapshot.normalize_path(target_file));
    let mut edges: Vec<CrossBoundaryEdge> = boundary_edges.to_vec();
    edges.extend(bridge_edges_from_snapshot(snapshot));
    edges.sort();
    edges.dedup();

    let graph = DeepGraph::build(snapshot, &edges);
    let roots = match graph.files.get(&file) {
        Some(index) => resolve_deep_targets(index, &file, symbol)?,
        None => {
            return Err(DeepImpactError::SymbolNotDefined {
                file,
                symbol: symbol.to_string(),
                defined: Vec::new(),
            });
        }
    };

    let mut reached: HashMap<SymbolRef, ReachInfo> = HashMap::new();
    let mut order: Vec<SymbolRef> = Vec::new();
    let mut queue: VecDeque<SymbolRef> = VecDeque::new();
    for root in &roots {
        reached.insert(
            root.clone(),
            ReachInfo {
                parent: None,
                via: String::new(),
                depth: 0,
                heuristic: false,
                external: false,
            },
        );
        queue.push_back(root.clone());
    }
    let mut truncated = false;
    while let Some(current) = queue.pop_front() {
        let depth = reached.get(&current).map_or(0, |reach| reach.depth);
        if depth >= options.max_depth {
            continue;
        }
        let mut hops = graph.consumers(&current);
        hops.sort_by(|a, b| a.node.cmp(&b.node).then_with(|| a.via.cmp(&b.via)));
        for hop in hops {
            if reached.contains_key(&hop.node) {
                continue;
            }
            if reached.len() >= DEEP_IMPACT_MAX_REACHED {
                truncated = true;
                break;
            }
            order.push(hop.node.clone());
            reached.insert(
                hop.node.clone(),
                ReachInfo {
                    parent: Some(current.clone()),
                    via: hop.via,
                    depth: depth + 1,
                    heuristic: hop.heuristic,
                    external: hop.external,
                },
            );
            queue.push_back(hop.node);
        }
        if truncated {
            break;
        }
    }

    let mut depth_histogram: Vec<usize> = Vec::new();
    for node in &order {
        if let Some(reach) = reached.get(node) {
            if depth_histogram.len() < reach.depth {
                depth_histogram.resize(reach.depth, 0);
            }
            depth_histogram[reach.depth - 1] += 1;
        }
    }

    // Leaf reachers: nothing else was reached through them.
    let parents: HashSet<&SymbolRef> = reached
        .values()
        .filter_map(|reach| reach.parent.as_ref())
        .collect();
    let mut prod: Vec<WitnessPath> = Vec::new();
    let mut test: Vec<WitnessPath> = Vec::new();
    let mut rust_test_cache: HashMap<String, Vec<(usize, usize)>> = HashMap::new();
    let mut frontier = 0usize;
    for node in &order {
        if parents.contains(node) {
            continue;
        }
        let path = witness_for(node, &reached);
        if reached
            .get(node)
            .is_some_and(|reach| reach.depth >= options.max_depth)
        {
            frontier += 1;
        }
        // The target itself may live in a test file; only the reaching side
        // decides the partition (covering whole test files as well as inline
        // `#[cfg(test)]` / `#[test]` items inside `src/*.rs`).
        let reaching = path.hops.len().saturating_sub(1);
        let is_test = path.hops.iter().take(reaching).any(|hop| {
            graph.file_is_test(&hop.file)
                || graph.symbol_is_in_rust_test_block(
                    &snapshot.metadata.roots,
                    &mut rust_test_cache,
                    &hop.file,
                    &hop.symbol,
                )
        });
        if is_test {
            test.push(path);
        } else {
            prod.push(path);
        }
    }
    let by_depth_then_text = |a: &WitnessPath, b: &WitnessPath| {
        a.depth
            .cmp(&b.depth)
            .then_with(|| a.render().cmp(&b.render()))
    };
    prod.sort_by(by_depth_then_text);
    test.sort_by(by_depth_then_text);

    let prod_total = prod.len();
    let test_total = test.len();
    let cap = options.limit.unwrap_or(usize::MAX);
    prod.truncate(cap);
    let prod_omitted = prod_total - prod.len();
    let (test_shown, test_omitted) = if options.include_tests {
        test.truncate(cap);
        let omitted = test_total - test.len();
        (test, omitted)
    } else {
        (Vec::new(), test_total)
    };

    let mut notes: Vec<String> = Vec::new();
    let any_heuristic = prod
        .iter()
        .chain(test_shown.iter())
        .any(|path| path.heuristic);
    if any_heuristic {
        notes.push(
            "~ use sites are attributed to the nearest preceding definition (definition ranges are not indexed); read each path as a witness, not a proof"
                .to_string(),
        );
    }
    if frontier > 0 {
        notes.push(format!(
            "{frontier} reacher(s) stopped at the depth limit ({}); pass --depth <N> to look further",
            options.max_depth
        ));
    }
    if truncated {
        notes.push(format!(
            "walk stopped at {DEEP_IMPACT_MAX_REACHED} reached symbols"
        ));
    }
    if order.is_empty() {
        notes.push(
            "no symbol-level consumers found in the indexed graph; this is absence of evidence (use sites come from `symbol_usages`), not proof of absence"
                .to_string(),
        );
    }

    Ok(DeepImpactResult {
        targets: roots,
        mode: if options.reverse {
            "reverse".to_string()
        } else {
            "blast_radius".to_string()
        },
        max_depth: options.max_depth,
        total_reached: order.len(),
        depth_histogram,
        prod_reachers: prod,
        test_reachers: test_shown,
        prod_total,
        test_total,
        prod_omitted,
        test_omitted,
        frontier,
        truncated,
        notes,
    })
}

/// Human-readable report, grouped by depth, bounded to the shared text budget.
pub fn format_deep_impact_text(result: &DeepImpactResult) -> String {
    let mut out = String::new();
    let heading = if result.mode == "reverse" {
        "Reverse reachers"
    } else {
        "Deep impact"
    };
    let names: Vec<String> = result
        .targets
        .iter()
        .map(|target| format!("{}::{}", target.file, target.symbol))
        .collect();
    out.push_str(&format!("{heading}: {}\n", names.join(", ")));
    let histogram = result
        .depth_histogram
        .iter()
        .enumerate()
        .map(|(index, count)| format!("d{}={}", index + 1, count))
        .collect::<Vec<_>>()
        .join(", ");
    out.push_str(&format!(
        "Reached {} symbol(s) within depth {}{}\n\n",
        result.total_reached,
        result.max_depth,
        if histogram.is_empty() {
            String::new()
        } else {
            format!(" ({histogram})")
        }
    ));

    let write_paths = |out: &mut String, paths: &[WitnessPath]| {
        for path in paths {
            out.push_str(&format!("d{}  {}\n", path.depth, path.render()));
        }
    };

    out.push_str(&format!("prod_reachers ({}):\n", result.prod_total));
    if result.prod_reachers.is_empty() {
        out.push_str("  (none)\n");
    }
    write_paths(&mut out, &result.prod_reachers);
    if let Some(tail) =
        crate::output_budget::more_tail(result.prod_omitted, "paths", "pass --limit <N> or --all")
    {
        out.push_str(&tail);
        out.push('\n');
    }

    out.push('\n');
    if result.test_reachers.is_empty() && result.test_omitted > 0 {
        out.push_str(&format!(
            "test_reachers: {} hidden (pass --include-tests)\n",
            result.test_total
        ));
    } else {
        out.push_str(&format!("test_reachers ({}):\n", result.test_total));
        write_paths(&mut out, &result.test_reachers);
        if let Some(tail) = crate::output_budget::more_tail(
            if result.test_reachers.is_empty() {
                0
            } else {
                result.test_omitted
            },
            "paths",
            "pass --limit <N> or --all",
        ) {
            out.push_str(&tail);
            out.push('\n');
        }
    }
    for note in &result.notes {
        out.push_str(&format!("\nnote: {note}\n"));
    }
    crate::output_budget::cap_to(
        &out,
        DEEP_IMPACT_TEXT_BUDGET,
        crate::output_budget::TEXT_HARD_BYTES,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::GraphEdge;

    fn mock_snapshot() -> Snapshot {
        let mut snapshot = Snapshot::new(vec!["src".to_string()]);

        // Setup dependency chain:
        // utils.ts <- app.ts <- page.tsx
        // utils.ts <- lib.ts <- other.tsx
        snapshot.edges.push(GraphEdge {
            from: "src/app.ts".to_string(),
            to: "src/utils.ts".to_string(),
            label: "import".to_string(),
        });
        snapshot.edges.push(GraphEdge {
            from: "src/page.tsx".to_string(),
            to: "src/app.ts".to_string(),
            label: "import".to_string(),
        });
        snapshot.edges.push(GraphEdge {
            from: "src/lib.ts".to_string(),
            to: "src/utils.ts".to_string(),
            label: "import".to_string(),
        });
        snapshot.edges.push(GraphEdge {
            from: "src/other.tsx".to_string(),
            to: "src/lib.ts".to_string(),
            label: "import".to_string(),
        });

        snapshot
    }

    #[test]
    fn reception_real_use_survives_containment_and_alternate_route() {
        for edges in [
            vec![
                ("owner.rs", "leaf.rs", "mod"),
                ("owner.rs", "leaf.rs", "use"),
                ("app.rs", "owner.rs", "use"),
            ],
            vec![
                ("owner.rs", "leaf.rs", "mod"),
                ("middle.rs", "leaf.rs", "use"),
                ("owner.rs", "middle.rs", "use"),
                ("app.rs", "owner.rs", "use"),
            ],
        ] {
            let mut snapshot = Snapshot::new(vec![".".into()]);
            snapshot.edges = edges
                .into_iter()
                .map(|(from, to, label)| GraphEdge {
                    from: from.into(),
                    to: to.into(),
                    label: label.into(),
                })
                .collect();
            let result = analyze_impact(&snapshot, "leaf.rs", &ImpactOptions::default());
            assert!(
                result
                    .transitive_consumers
                    .iter()
                    .any(|c| c.file == "app.rs"),
                "{result:?}"
            );
            assert_eq!(
                result.total_affected,
                result.propagation.depth_histogram.iter().sum::<usize>()
            );
        }
    }

    #[test]
    fn test_analyze_impact_direct_consumers() {
        let snapshot = mock_snapshot();
        let options = ImpactOptions::default();

        let result = analyze_impact(&snapshot, "src/utils.ts", &options);

        assert_eq!(result.target, "src/utils.ts");
        assert_eq!(result.direct_consumers.len(), 2); // app.ts and lib.ts
        assert!(
            result
                .direct_consumers
                .iter()
                .any(|e| e.file == "src/app.ts")
        );
        assert!(
            result
                .direct_consumers
                .iter()
                .any(|e| e.file == "src/lib.ts")
        );
    }

    #[test]
    fn test_analyze_impact_transitive_consumers() {
        let snapshot = mock_snapshot();
        let options = ImpactOptions::default();

        let result = analyze_impact(&snapshot, "src/utils.ts", &options);

        assert_eq!(result.transitive_consumers.len(), 2); // page.tsx and other.tsx
        assert!(
            result
                .transitive_consumers
                .iter()
                .any(|e| e.file == "src/page.tsx" && e.depth == 2)
        );
        assert!(
            result
                .transitive_consumers
                .iter()
                .any(|e| e.file == "src/other.tsx" && e.depth == 2)
        );
    }

    #[test]
    fn test_analyze_impact_total_affected() {
        let snapshot = mock_snapshot();
        let options = ImpactOptions::default();

        let result = analyze_impact(&snapshot, "src/utils.ts", &options);

        assert_eq!(result.total_affected, 4); // 2 direct + 2 transitive
        assert_eq!(result.max_depth, 2);
        assert_eq!(result.propagation.depth_histogram, vec![2, 2]);
        assert_eq!(result.propagation.declaration_consumers, 0);
        assert_eq!(result.propagation.unrestricted_reach, 4);
    }

    /// A Rust `mod` declaration binds the module into the crate; the
    /// declaring file is a consumer, but its importers are not affected by
    /// the declared module. Walking through the declaration made every
    /// module's radius equal the whole crate.
    #[test]
    fn test_mod_declaration_edges_are_listed_but_not_expanded() {
        let mut snapshot = Snapshot::new(vec!["src".to_string()]);
        // lib.rs declares `mod commands;`; app.rs and main.rs use lib.rs.
        snapshot.edges.push(GraphEdge {
            from: "src/lib.rs".to_string(),
            to: "src/commands.rs".to_string(),
            label: "mod".to_string(),
        });
        snapshot.edges.push(GraphEdge {
            from: "src/app.rs".to_string(),
            to: "src/lib.rs".to_string(),
            label: "import".to_string(),
        });
        snapshot.edges.push(GraphEdge {
            from: "src/main.rs".to_string(),
            to: "src/app.rs".to_string(),
            label: "import".to_string(),
        });
        // A real importer of the module still propagates.
        snapshot.edges.push(GraphEdge {
            from: "src/handler.rs".to_string(),
            to: "src/commands.rs".to_string(),
            label: "import".to_string(),
        });
        snapshot.edges.push(GraphEdge {
            from: "src/server.rs".to_string(),
            to: "src/handler.rs".to_string(),
            label: "import".to_string(),
        });

        let result = analyze_impact(&snapshot, "src/commands.rs", &ImpactOptions::default());

        let direct: Vec<(&str, &str)> = result
            .direct_consumers
            .iter()
            .map(|e| (e.file.as_str(), e.import_type.as_str()))
            .collect();
        assert_eq!(
            direct,
            vec![("src/handler.rs", "import"), ("src/lib.rs", "mod")],
            "declarer stays a listed direct consumer"
        );
        let transitive: Vec<&str> = result
            .transitive_consumers
            .iter()
            .map(|e| e.file.as_str())
            .collect();
        assert_eq!(
            transitive,
            vec!["src/server.rs"],
            "importers of the declaring file must not be counted: {transitive:?}"
        );
        assert_eq!(result.total_affected, 3);
        assert_eq!(result.propagation.declaration_consumers, 1);
        assert_eq!(
            result.propagation.unrestricted_reach, 5,
            "the open walk names what the fence removed"
        );
        assert_eq!(result.propagation.depth_histogram, vec![2, 1]);

        let text = format_impact_text(&result);
        assert!(text.contains("1 declaration consumer(s) (`mod`) listed, not expanded"));
        assert!(text.contains("an unrestricted walk would report 5 files"));
        assert!(text.contains("would affect 3 files"));
    }

    #[test]
    fn test_impact_json_carries_propagation() {
        let snapshot = mock_snapshot();
        let result = analyze_impact(&snapshot, "src/utils.ts", &ImpactOptions::default());
        let json = serde_json::to_value(&result).expect("serializes");
        assert_eq!(json["propagation"]["declaration_consumers"], 0);
        assert_eq!(json["propagation"]["unrestricted_reach"], 4);
        assert_eq!(
            json["propagation"]["depth_histogram"],
            serde_json::json!([2, 2])
        );
    }

    #[test]
    fn test_analyze_impact_depth_limit() {
        let snapshot = mock_snapshot();
        let options = ImpactOptions {
            max_depth: Some(1),
            include_reexports: true,
        };

        let result = analyze_impact(&snapshot, "src/utils.ts", &options);

        assert_eq!(result.direct_consumers.len(), 2); // app.ts and lib.ts
        assert_eq!(result.transitive_consumers.len(), 0); // Depth limited
        assert_eq!(result.total_affected, 2);
    }

    #[test]
    fn test_analyze_impact_no_consumers() {
        let snapshot = mock_snapshot();
        let options = ImpactOptions::default();

        let result = analyze_impact(&snapshot, "src/page.tsx", &options);

        assert_eq!(result.total_affected, 0);
        assert_eq!(result.direct_consumers.len(), 0);
        assert_eq!(result.transitive_consumers.len(), 0);
    }

    #[test]
    fn test_format_impact_text() {
        let snapshot = mock_snapshot();
        let options = ImpactOptions::default();

        let result = analyze_impact(&snapshot, "src/utils.ts", &options);
        let output = format_impact_text(&result);

        assert!(output.contains("Impact analysis for: src/utils.ts"));
        assert!(output.contains("Direct consumers"));
        assert!(output.contains("Transitive impact"));
        assert!(output.contains("would affect 4 files"));
    }

    #[test]
    fn test_format_impact_text_no_consumers() {
        let snapshot = mock_snapshot();
        let options = ImpactOptions::default();

        let result = analyze_impact(&snapshot, "src/page.tsx", &options);
        let output = format_impact_text(&result);

        assert!(output.contains("Impact analysis for: src/page.tsx"));
        assert!(output.contains("No consumers found in the indexed import graph"));
        assert!(output.contains(COVERAGE_INCOMPLETE_DIAGNOSTIC));
        assert!(
            !output.to_ascii_lowercase().contains("safe to remove"),
            "zero-consumer output must never claim removal safety without proven coverage: {output}"
        );
    }

    #[test]
    fn test_analyze_impact_coverage_fails_closed_by_default() {
        let snapshot = mock_snapshot();
        let options = ImpactOptions::default();

        let result = analyze_impact(&snapshot, "src/page.tsx", &options);

        assert!(
            !result.coverage.is_complete(),
            "no analyzer proves these surfaces yet; coverage must default to incomplete"
        );
        assert_eq!(
            result.coverage.gaps(),
            vec![
                "package manifests",
                "build scripts (Make, build.rs)",
                "CI workflows",
                "test harnesses",
                "framework/runtime dispatch",
            ]
        );
    }

    #[test]
    fn test_format_impact_text_proven_coverage_still_never_says_safe() {
        // Fixture encoding of "coverage proven": every GraphCoverage flag is
        // explicitly set true on the result. Only then does the zero-consumer
        // branch drop the incomplete-coverage diagnostic — and even that path
        // reports facts (no consumers, coverage complete), not removal advice.
        let snapshot = mock_snapshot();
        let options = ImpactOptions::default();

        let mut result = analyze_impact(&snapshot, "src/page.tsx", &options);
        result.coverage = GraphCoverage {
            package_manifests: true,
            build_scripts: true,
            ci_workflows: true,
            test_harnesses: true,
            framework_dispatch: true,
        };
        let output = format_impact_text(&result);

        assert!(output.contains("graph coverage is proven complete"));
        assert!(!output.contains(COVERAGE_INCOMPLETE_DIAGNOSTIC));
        assert!(!output.to_ascii_lowercase().contains("safe to remove"));
    }

    #[test]
    fn test_impact_json_carries_coverage_accounting() {
        let snapshot = mock_snapshot();
        let options = ImpactOptions::default();

        let result = analyze_impact(&snapshot, "src/page.tsx", &options);
        let json = serde_json::to_value(&result).expect("serializes");

        let coverage = json
            .get("coverage")
            .expect("coverage accounting must be visible in the JSON schema");
        assert_eq!(coverage["package_manifests"], false);
        assert_eq!(coverage["framework_dispatch"], false);
    }

    #[test]
    fn test_impact_chain_tracking() {
        let snapshot = mock_snapshot();
        let options = ImpactOptions::default();

        let result = analyze_impact(&snapshot, "src/utils.ts", &options);

        // Verify chain tracking for transitive consumers
        for entry in &result.transitive_consumers {
            assert!(!entry.chain.is_empty());
            assert_eq!(entry.chain[0], "src/utils.ts"); // Chain should start with target
            assert_eq!(entry.chain.last().unwrap(), &entry.file); // Chain should end with consumer
            assert_eq!(entry.chain.len(), entry.depth + 1); // Chain length should match depth + 1
        }
    }

    #[test]
    fn test_depth_calculation() {
        let snapshot = mock_snapshot();
        let options = ImpactOptions::default();

        let result = analyze_impact(&snapshot, "src/utils.ts", &options);

        // Direct consumers should have depth 1
        for entry in &result.direct_consumers {
            assert_eq!(entry.depth, 1);
        }

        // Transitive consumers should have depth > 1
        for entry in &result.transitive_consumers {
            assert!(entry.depth > 1);
        }

        // Max depth should match the deepest consumer
        let max_consumer_depth = result
            .direct_consumers
            .iter()
            .chain(result.transitive_consumers.iter())
            .map(|e| e.depth)
            .max()
            .unwrap_or(0);
        assert_eq!(result.max_depth, max_consumer_depth);
    }

    #[test]
    fn test_normalize_path_strips_leading_slash() {
        let path = "./src/utils.ts";
        let normalized = normalize_path(path);
        assert_eq!(normalized, "src/utils.ts");
    }

    #[test]
    fn test_normalize_path_index_variants() {
        assert_eq!(
            normalize_path("src/components/index.ts"),
            "src/components/index.ts"
        );
        assert_eq!(
            normalize_path("src/components/index.tsx"),
            "src/components/index.tsx"
        );
        assert_eq!(
            normalize_path("src/components/index.js"),
            "src/components/index.js"
        );
    }

    #[test]
    fn test_build_reverse_dependency_map() {
        let snapshot = mock_snapshot();
        let reverse_deps = build_reverse_dependency_map(&snapshot, &[]);

        // utils.ts should have two importers: app.ts and lib.ts
        assert!(reverse_deps.contains_key("src/utils.ts"));
        let utils_importers = &reverse_deps["src/utils.ts"];
        assert_eq!(utils_importers.len(), 2);
        assert!(utils_importers.iter().any(|(f, _)| f == "src/app.ts"));
        assert!(utils_importers.iter().any(|(f, _)| f == "src/lib.ts"));

        // app.ts should have one importer: page.tsx
        assert!(reverse_deps.contains_key("src/app.ts"));
        let app_importers = &reverse_deps["src/app.ts"];
        assert_eq!(app_importers.len(), 1);
        assert_eq!(app_importers[0].0, "src/page.tsx");
    }

    #[test]
    fn test_import_type_preserved() {
        let snapshot = mock_snapshot();
        let options = ImpactOptions::default();

        let result = analyze_impact(&snapshot, "src/utils.ts", &options);

        // All entries should have import_type preserved from edges
        for entry in &result.direct_consumers {
            assert_eq!(entry.import_type, "import");
        }
    }

    #[test]
    fn test_max_depth_zero() {
        let snapshot = Snapshot::new(vec!["src".to_string()]);
        let options = ImpactOptions {
            max_depth: Some(0),
            include_reexports: true,
        };

        let result = analyze_impact(&snapshot, "src/utils.ts", &options);

        // With max_depth = 0, nothing should be found
        assert_eq!(result.total_affected, 0);
        assert_eq!(result.max_depth, 0);
    }

    #[test]
    fn test_max_depth_two() {
        let snapshot = mock_snapshot();
        let options = ImpactOptions {
            max_depth: Some(2),
            include_reexports: true,
        };

        let result = analyze_impact(&snapshot, "src/utils.ts", &options);

        // Should find direct (depth 1) and transitive (depth 2)
        assert_eq!(result.direct_consumers.len(), 2);
        assert_eq!(result.transitive_consumers.len(), 2);
        assert_eq!(result.max_depth, 2);
    }

    #[test]
    fn test_sorting_by_file_path() {
        let snapshot = mock_snapshot();
        let options = ImpactOptions::default();

        let result = analyze_impact(&snapshot, "src/utils.ts", &options);

        // Direct consumers should be sorted by file path
        for i in 1..result.direct_consumers.len() {
            assert!(result.direct_consumers[i - 1].file <= result.direct_consumers[i].file);
        }

        // Transitive consumers should be sorted by depth first, then file path
        for i in 1..result.transitive_consumers.len() {
            let prev = &result.transitive_consumers[i - 1];
            let curr = &result.transitive_consumers[i];
            assert!(
                prev.depth < curr.depth || (prev.depth == curr.depth && prev.file <= curr.file)
            );
        }
    }
}

#[cfg(test)]
mod target_resolution_tests {
    use super::*;
    use crate::types::FileAnalysis;

    fn snapshot_with(paths: &[&str]) -> Snapshot {
        let mut snapshot = Snapshot::new(Vec::new());
        for path in paths {
            snapshot.files.push(FileAnalysis::new((*path).to_string()));
        }
        snapshot
    }

    #[test]
    fn exact_and_unique_suffix_targets_resolve() {
        let snapshot = snapshot_with(&["src/impact.rs", "src/not_impact.rs", "src/lib.rs"]);
        assert_eq!(
            resolve_impact_target(&snapshot, "./src/impact.rs").unwrap(),
            "src/impact.rs"
        );
        assert_eq!(
            resolve_impact_target(&snapshot, "lib.rs").unwrap(),
            "src/lib.rs"
        );
    }

    #[test]
    fn missing_target_is_a_typed_error_with_suggestions_not_zero_consumers() {
        let snapshot = snapshot_with(&["src/impact.rs", "src/lib.rs"]);
        let err = resolve_impact_target(&snapshot, "src/impct.rs").unwrap_err();
        match &err {
            ImpactTargetError::NotInSnapshot { suggestions, .. } => {
                assert_eq!(
                    suggestions.first().map(String::as_str),
                    Some("src/impact.rs")
                );
            }
            other => panic!("expected NotInSnapshot, got {other:?}"),
        }
        assert!(err.to_string().contains("File not found in snapshot"));
    }

    #[test]
    fn partial_path_matching_several_files_is_ambiguous() {
        let snapshot = snapshot_with(&["a/mod.rs", "b/mod.rs"]);
        let err = resolve_impact_target(&snapshot, "mod.rs").unwrap_err();
        assert!(matches!(err, ImpactTargetError::Ambiguous { .. }));
        assert_eq!(err.candidates().len(), 2);
    }

    #[test]
    fn live_resolution_requires_the_file_on_disk() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/kept.rs"), "").unwrap();
        let mut snapshot = snapshot_with(&["src/kept.rs", "src/deleted.rs"]);
        snapshot.metadata.roots = vec![dir.path().display().to_string()];
        assert_eq!(
            resolve_live_impact_target(&snapshot, dir.path(), "src/kept.rs").unwrap(),
            "src/kept.rs"
        );
        let err = resolve_live_impact_target(&snapshot, dir.path(), "src/deleted.rs").unwrap_err();
        assert!(matches!(err, ImpactTargetError::MissingOnDisk { .. }));
    }

    #[test]
    fn edit_distance_is_bounded() {
        assert_eq!(bounded_edit_distance("impact.rs", "impct.rs", 3), Some(1));
        assert_eq!(bounded_edit_distance("a", "abcdef", 3), None);
    }
}
