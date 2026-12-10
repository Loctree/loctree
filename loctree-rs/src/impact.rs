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
    // Build reverse dependency map for efficient lookup
    let reverse_deps = build_reverse_dependency_map(snapshot);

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
fn build_reverse_dependency_map(snapshot: &Snapshot) -> HashMap<String, Vec<(String, String)>> {
    let mut map: HashMap<String, Vec<(String, String)>> = HashMap::new();

    for edge in &snapshot.edges {
        let from = normalize_path(&edge.from);
        let to = normalize_path(&edge.to);
        let label = edge.label.clone();

        map.entry(to).or_default().push((from, label));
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
        let reverse_deps = build_reverse_dependency_map(&snapshot);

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
