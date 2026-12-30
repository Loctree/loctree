//! Canonical compact `repo-view` builder shared by CLI `loct repo-view` and MCP `repo-view`.
//!
//! Computes a bounded overview directly from a loaded [`Snapshot`] without
//! triggering full-disk lint passes or unbounded `AgentBundle` dumps. Cycle,
//! twin, and dead-export counts read from the same canonical pipelines as
//! `loct cycles`, `loct findings`, `loct follow`, and `loct dead`.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::analyzer::cycles::find_cycles_classified_with_lazy;
use crate::analyzer::dead_parrots::compute_dead_truth;
use crate::analyzer::health_inputs::{canonical_exact_twins_with_sources, counts_as_dead_defect};
use crate::analyzer::twins::{TwinSources, omit_from_duplicate_groups};
use crate::atlas::{checked_atlas_dir, read_compatible_manifest};
use crate::metrics::{repository_metrics, top_hubs_by_importers_direct};
use crate::snapshot::{Snapshot, SnapshotAuthority};
use crate::suppressions::ReviewedView;

/// Maximum number of hub files surfaced in `top_hubs`.
pub const REPO_VIEW_MAX_TOP_HUBS: usize = 5;

/// Maximum number of high-confidence dead exports surfaced in `quick_wins.dead_to_remove`.
pub const REPO_VIEW_MAX_DEAD_TO_REMOVE: usize = 10;

/// Compact repository overview shared across CLI and MCP `repo-view`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RepoView {
    pub project: String,
    pub context_atlas: Option<RepoViewContextAtlas>,
    pub snapshot: SnapshotAuthority,
    pub summary: RepoViewSummary,
    pub health: RepoViewHealth,
    pub top_hubs: Vec<RepoViewHub>,
    pub quick_wins: RepoViewQuickWins,
    pub next_steps: Vec<String>,
}

/// Materialized Context Atlas availability and freshness metadata.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RepoViewContextAtlas {
    pub protocol: String,
    pub status: String,
    pub atlas_dir: PathBuf,
    pub manifest: PathBuf,
    pub recommended_start: PathBuf,
    pub atlas_snapshot: Option<String>,
    pub current_snapshot: String,
    pub freshness_note: String,
    pub message: String,
}

/// High-level size and language summary for the repository snapshot.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RepoViewSummary {
    pub files: usize,
    pub total_loc: usize,
    pub edges: usize,
    pub languages: Vec<String>,
}

/// Canonical health signal counts for the repository snapshot.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RepoViewHealth {
    pub dead_exports: RepoViewDeadExports,
    pub cycles: usize,
    pub lazy_cycles: usize,
    pub twins: usize,
}

/// Dead-export totals broken down by high-confidence actionability.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RepoViewDeadExports {
    pub total: usize,
    pub high_confidence: usize,
}

/// High fan-in module summary entry.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RepoViewHub {
    pub file: String,
    pub importers: usize,
    pub importers_direct: usize,
    pub import_edges: usize,
    pub loc: usize,
}

/// Bounded actionable quick-win summary.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RepoViewQuickWins {
    pub dead_to_remove: Vec<RepoViewDeadCandidate>,
    pub dead_to_remove_total: usize,
    pub dead_to_remove_truncated: bool,
}

/// Compact dead-export removal candidate.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RepoViewDeadCandidate {
    pub file: String,
    pub symbol: String,
}

/// Build the canonical compact `RepoView` overview from a loaded snapshot.
pub fn build_repo_view(snapshot: &Snapshot, project: &Path) -> RepoView {
    let metrics = repository_metrics(snapshot);

    // Dead exports — canonical dead pipeline, the same source as
    // `loct dead` / `loct twins` / `loct findings`.
    let dead_exports = compute_dead_truth(snapshot).dead;
    let mut dead_high: Vec<_> = dead_exports
        .iter()
        .filter(|d| counts_as_dead_defect(d))
        .collect();
    dead_high.sort_by(|a, b| a.file.cmp(&b.file).then_with(|| a.symbol.cmp(&b.symbol)));

    // Cycles — strict cycles as primary count (excluding lazy_import/call/type_import/mod)
    // filtered by ReviewedView::cycle_suppressed, matching `loct cycles` / `findings` / `follow`.
    let edges: Vec<(String, String, String)> = snapshot
        .edges
        .iter()
        .map(|e| (e.from.clone(), e.to.clone(), e.label.clone()))
        .collect();
    let (mut strict_cycles, mut lazy_cycles) = find_cycles_classified_with_lazy(&edges);
    let view = if snapshot.metadata.roots.len() > 1 {
        ReviewedView::for_snapshot(snapshot)
    } else {
        ReviewedView::for_root(project)
    };
    strict_cycles.retain(|cycle| !view.cycle_suppressed(&cycle.nodes));
    lazy_cycles.retain(|cycle| !view.cycle_suppressed(&cycle.nodes));

    // Twins — canonical exact twins with semantic idiom suppression and
    // duplicate-group omission, matching `structural_defects` / `findings`.
    let exact_twins = canonical_exact_twins_with_sources(
        &snapshot.files,
        snapshot.semantic_facts.as_ref(),
        false,
        &mut TwinSources::for_request(snapshot, project),
    );
    let twins_count = exact_twins
        .iter()
        .filter(|twin| !omit_from_duplicate_groups(twin))
        .count();

    let top_hubs = top_hubs_by_importers_direct(snapshot, REPO_VIEW_MAX_TOP_HUBS)
        .into_iter()
        .map(|metric| RepoViewHub {
            file: metric.file,
            importers: metric.importers_direct,
            importers_direct: metric.importers_direct,
            import_edges: metric.import_edges,
            loc: metric.loc,
        })
        .collect();

    let mut languages: Vec<String> = snapshot.metadata.languages.iter().cloned().collect();
    languages.sort();

    let dead_to_remove_total = dead_high.len();
    let dead_to_remove: Vec<RepoViewDeadCandidate> = dead_high
        .into_iter()
        .take(REPO_VIEW_MAX_DEAD_TO_REMOVE)
        .map(|d| RepoViewDeadCandidate {
            file: d.file.clone(),
            symbol: d.symbol.clone(),
        })
        .collect();
    let dead_to_remove_truncated = dead_to_remove_total > dead_to_remove.len();

    RepoView {
        project: project.display().to_string(),
        context_atlas: build_context_atlas_status(project),
        snapshot: snapshot.authority_report(project),
        summary: RepoViewSummary {
            files: metrics.file_count,
            total_loc: metrics.total_loc,
            edges: metrics.edge_count,
            languages,
        },
        health: RepoViewHealth {
            dead_exports: RepoViewDeadExports {
                total: dead_exports.len(),
                high_confidence: dead_to_remove_total,
            },
            cycles: strict_cycles.len(),
            lazy_cycles: lazy_cycles.len(),
            twins: twins_count,
        },
        top_hubs,
        quick_wins: RepoViewQuickWins {
            dead_to_remove,
            dead_to_remove_total,
            dead_to_remove_truncated,
        },
        next_steps: vec![
            "slice(file) - before modifying any file".to_string(),
            "find(name) - before creating anything new".to_string(),
            "impact(file) - before deleting or major refactor".to_string(),
            "follow(all) - pursue signals before commits".to_string(),
        ],
    }
}

fn build_context_atlas_status(project: &Path) -> Option<RepoViewContextAtlas> {
    let atlas_dir = checked_atlas_dir(project).ok()?;
    read_compatible_manifest(&atlas_dir).ok()?;
    let atlas_manifest = atlas_dir.join("manifest.md");
    if !atlas_manifest.exists() {
        return None;
    }

    let receipt_path = atlas_dir.join("receipt.json");
    // Use the same git probe (Snapshot::git_context_for on the canonical
    // project root) that materialize_context_atlas uses when stamping the
    // receipt. Mixing snapshot.metadata.git_* with a canonical-root probe
    // produces false "stale" verdicts whenever metadata is contaminated
    // by an outer repo's git state.
    let canonical_project = project
        .canonicalize()
        .unwrap_or_else(|_| project.to_path_buf());
    let live_git = Snapshot::git_context_for(&canonical_project);
    let live_branch = live_git.branch.as_deref().unwrap_or("unknown");
    let live_commit = live_git.commit.as_deref().unwrap_or("unknown");
    let live_snapshot_tag = format!("{live_branch}@{live_commit}");

    let atlas_snapshot_tag = fs::read_to_string(&receipt_path)
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .and_then(|value| {
            value
                .get("snapshot")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        });

    let (status, freshness_note) = match atlas_snapshot_tag.as_deref() {
        Some(tag) if tag == live_snapshot_tag => (
            "atlas_available",
            "Atlas matches current snapshot.".to_string(),
        ),
        Some(_) => (
            "atlas_stale",
            "Atlas was materialized against a different snapshot. Re-run `loct context --full` to refresh cards before relying on them."
                .to_string(),
        ),
        None => (
            "atlas_unknown_freshness",
            "Atlas exists but receipt.json is missing or unreadable. Re-run `loct context --full` to refresh."
                .to_string(),
        ),
    };

    let message = if status == "atlas_available" {
        "This repo has a materialized Context Atlas. Read manifest.md, then core/structural/runtime cards before broad architectural decisions.".to_string()
    } else {
        format!("{freshness_note} Cards may misrepresent current code state until refreshed.")
    };

    Some(RepoViewContextAtlas {
        protocol: "loctree.context_atlas.v1".to_string(),
        status: status.to_string(),
        recommended_start: atlas_dir.join("00-core-map.md"),
        atlas_dir,
        manifest: atlas_manifest,
        atlas_snapshot: atlas_snapshot_tag,
        current_snapshot: live_snapshot_tag,
        freshness_note,
        message,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::semantic::{Classifier, IdiomTag, RuntimeRole, SemanticFacts, TagSource};
    use crate::snapshot::GraphEdge;
    use crate::types::{ExportSymbol, FileAnalysis, SignatureUse, SignatureUseKind};

    fn make_export(name: &str, line: usize) -> ExportSymbol {
        ExportSymbol::new(name.to_string(), "function", "named", Some(line))
    }

    fn push_sig(file: &mut FileAnalysis, function: &str) {
        file.signature_uses.push(SignatureUse {
            function: function.to_string(),
            usage: SignatureUseKind::Parameter,
            type_name: "string".to_string(),
            line: Some(1),
        });
        file.signature_uses.push(SignatureUse {
            function: function.to_string(),
            usage: SignatureUseKind::Return,
            type_name: "number".to_string(),
            line: Some(1),
        });
    }

    #[test]
    fn build_repo_view_excludes_lazy_call_cycles_and_idiom_twins_and_bounds_output() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        for path in [
            "strict_a.ts",
            "strict_b.ts",
            "lazy_a.ts",
            "lazy_b.ts",
            "call_a.ts",
            "call_b.ts",
        ] {
            fs::write(root.join(path), "export function dupHelper() {}\n").expect("write source");
        }

        let mut snapshot = Snapshot::new(vec![root.display().to_string()]);

        // Strict cycle: strict_a.ts <-> strict_b.ts
        // Lazy cycle: lazy_a.ts -> (lazy_import) lazy_b.ts -> (import) lazy_a.ts
        // Call cycle: call_a.ts -> (call) call_b.ts -> (call) call_a.ts
        for path in [
            "strict_a.ts",
            "strict_b.ts",
            "lazy_a.ts",
            "lazy_b.ts",
            "call_a.ts",
            "call_b.ts",
        ] {
            let mut file = FileAnalysis::new(path.to_string());
            file.language = "ts".to_string();
            file.loc = 20;
            snapshot.files.push(file);
        }

        // Real exact twin across two TS files + idiom twin (e.g. usage) tagged in semantic_facts
        snapshot.files[0].exports.push(make_export("dupHelper", 1));
        push_sig(&mut snapshot.files[0], "dupHelper");
        snapshot.files[1].exports.push(make_export("dupHelper", 1));
        push_sig(&mut snapshot.files[1], "dupHelper");
        snapshot.files[2].exports.push(make_export("usage", 1));
        push_sig(&mut snapshot.files[2], "usage");
        snapshot.files[3].exports.push(make_export("usage", 1));
        push_sig(&mut snapshot.files[3], "usage");

        // Add >10 dead exports to verify quick_wins capping
        for i in 0..15 {
            snapshot.files[4]
                .exports
                .push(make_export(&format!("deadExport{i:02}"), i + 10));
        }

        let mut facts = SemanticFacts::default();
        for path in ["lazy_a.ts", "lazy_b.ts"] {
            facts.idiom_tags.insert(
                format!("{path}::usage"),
                vec![IdiomTag {
                    name: "cli_usage".to_string(),
                    classifier: Classifier::HelpPrinter,
                    runtime_role: RuntimeRole::UserFacing,
                    source: TagSource::EmbeddedDefault,
                    reasoning: "CLI usage helper".to_string(),
                }],
            );
        }
        snapshot.semantic_facts = Some(facts);

        snapshot.edges = vec![
            GraphEdge {
                from: "strict_a.ts".to_string(),
                to: "strict_b.ts".to_string(),
                label: "import".to_string(),
            },
            GraphEdge {
                from: "strict_b.ts".to_string(),
                to: "strict_a.ts".to_string(),
                label: "import".to_string(),
            },
            GraphEdge {
                from: "lazy_a.ts".to_string(),
                to: "lazy_b.ts".to_string(),
                label: "lazy_import".to_string(),
            },
            GraphEdge {
                from: "lazy_b.ts".to_string(),
                to: "lazy_a.ts".to_string(),
                label: "import".to_string(),
            },
            GraphEdge {
                from: "call_a.ts".to_string(),
                to: "call_b.ts".to_string(),
                label: "call".to_string(),
            },
            GraphEdge {
                from: "call_b.ts".to_string(),
                to: "call_a.ts".to_string(),
                label: "call".to_string(),
            },
        ];

        let view = build_repo_view(&snapshot, root);

        // Strict cycle = 1 (call cycle excluded completely, lazy cycle counted separately)
        assert_eq!(view.health.cycles, 1);
        assert_eq!(view.health.lazy_cycles, 1);

        // Idiom twin `usage` filtered out; only `dupHelper` remains
        assert_eq!(view.health.twins, 1);

        // Quick wins capped at REPO_VIEW_MAX_DEAD_TO_REMOVE while totals stay accurate
        assert_eq!(
            view.quick_wins.dead_to_remove.len(),
            REPO_VIEW_MAX_DEAD_TO_REMOVE
        );
        assert!(view.quick_wins.dead_to_remove_total >= 15);
        assert!(view.quick_wins.dead_to_remove_truncated);
        assert_eq!(
            view.health.dead_exports.high_confidence,
            view.quick_wins.dead_to_remove_total
        );

        let serialized = serde_json::to_string_pretty(&view).expect("serialize repo view");
        assert!(
            serialized.len() < 8_192,
            "compact repo-view JSON must stay bounded, got {} bytes",
            serialized.len()
        );
    }
}
