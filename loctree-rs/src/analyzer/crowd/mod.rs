//! Crowd detection - find groups of files with similar import patterns
//!
//! Detects "functional crowds" - multiple files clustering around the same
//! functionality (e.g., 3 hooks handling "message" state, 2 components rendering messages).

pub mod clustering;
pub mod output;
pub mod similarity;
pub mod types;

pub use clustering::{cluster_by_name, detect_name_patterns};
pub use output::*;
pub use similarity::{
    EdgeIndex, ImporterCounts, build_import_sets, count_importers, count_importers_direct_edges,
    count_importers_transitive, jaccard_similarity, similarity_matrix,
};
pub use types::*;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::snapshot::GraphEdge;
use crate::types::FileAnalysis;

/// Pattern-independent inputs of crowd detection: import sets and importer
/// counts for every file. Computed once per run and shared by every pattern;
/// recomputing them per pattern multiplied the whole edge walk by the number
/// of patterns.
struct CrowdContext {
    import_sets: HashMap<String, HashSet<String>>,
    export_sets: HashMap<String, BTreeSet<String>>,
    counts: ImporterCounts,
}

impl CrowdContext {
    fn new(files: &[FileAnalysis], edges: Option<&[GraphEdge]>) -> Self {
        let counts = match edges {
            Some(edges) => ImporterCounts::from_edges(files, edges),
            None => ImporterCounts::from_imports(files),
        };
        Self {
            import_sets: build_import_sets(files),
            export_sets: files
                .iter()
                .map(|file| {
                    let names = file
                        .exports
                        .iter()
                        // File-private declarations cannot collide across files.
                        .filter(|export| {
                            !matches!(export.access.as_str(), "private" | "fileprivate")
                        })
                        .map(|export| export.name.as_str())
                        // Default/star markers are not shared named identities.
                        .filter(|name| !matches!(*name, "" | "default" | "*"))
                        .map(str::to_string)
                        .collect();
                    (file.path.clone(), names)
                })
                .collect(),
            counts,
        }
    }
}

/// Detect a crowd around a specific pattern
/// Note: For accurate importer counts with re-exports, use detect_crowd_with_edges
pub fn detect_crowd(files: &[FileAnalysis], pattern: &str) -> Crowd {
    detect_crowd_in_context(files, pattern, &CrowdContext::new(files, None))
}

/// Detect a crowd around a specific pattern with transitive importer counting
/// This follows re-export chains (barrel files) for accurate importer counts
pub fn detect_crowd_with_edges(
    files: &[FileAnalysis],
    pattern: &str,
    edges: &[GraphEdge],
) -> Crowd {
    detect_crowd_in_context(files, pattern, &CrowdContext::new(files, Some(edges)))
}

fn detect_crowd_in_context(files: &[FileAnalysis], pattern: &str, ctx: &CrowdContext) -> Crowd {
    // 1. Find files matching the pattern by name
    let mut matching_files = cluster_by_name(files, pattern);
    matching_files.sort();
    matching_files.dedup();

    if matching_files.is_empty() {
        return Crowd {
            pattern: pattern.to_string(),
            members: vec![],
            score: 0.0,
            issues: vec![],
            context_type: None,
        };
    }

    // 2. Import sets and importer counts come from the shared context.
    let import_sets = &ctx.import_sets;
    let importer_counts = &ctx.counts.transitive;
    let direct_counts = &ctx.counts.direct;

    // 3. Calculate similarities between crowd members
    let similarities = similarity_matrix(&matching_files, import_sets);

    // 4. Build crowd members with stats
    let mut members: Vec<CrowdMember> = matching_files
        .iter()
        .map(|path| {
            let importer_count = importer_counts.get(path).copied().unwrap_or(0);
            let importer_count_direct = direct_counts.get(path).copied().unwrap_or(0);
            let similarity_scores: Vec<(String, f32)> = similarities
                .iter()
                .filter(|(a, b, _)| a == path || b == path)
                .map(|(a, b, score)| {
                    let other = if a == path { b } else { a };
                    (other.clone(), *score)
                })
                .collect();

            // Find the FileAnalysis for this path to get is_test flag
            let is_test = files
                .iter()
                .find(|f| &f.path == path)
                .map(|f| f.is_test)
                .unwrap_or(false);

            CrowdMember {
                file: path.clone(),
                match_reason: MatchReason::NameMatch {
                    matched: pattern.to_string(),
                },
                importer_count,
                importer_count_direct,
                similarity_scores,
                is_test,
            }
        })
        .collect();

    // Sort by importer count (most popular first)
    members.sort_by(|a, b| {
        b.importer_count
            .cmp(&a.importer_count)
            .then_with(|| a.file.cmp(&b.file))
    });

    // 5. Detect issues
    let issues = detect_issues(&members, &ctx.export_sets);

    // 6. Calculate crowd score
    let score = calculate_crowd_score(&issues);

    // 7. Infer context type
    let context_type = infer_context_type(pattern, &members);

    Crowd {
        pattern: pattern.to_string(),
        members,
        score,
        issues,
        context_type,
    }
}

/// Detect issues in a crowd
fn detect_issues(
    members: &[CrowdMember],
    export_sets: &HashMap<String, BTreeSet<String>>,
) -> Vec<CrowdIssue> {
    let mut issues = Vec::new();
    let mut by_path: Vec<_> = members.iter().collect();
    by_path.sort_by_key(|member| &member.file);

    // Identity contract: exact, case-sensitive leaf stem, removing only the
    // final extension. Keep namespace, platform and test suffixes intact.
    let mut names: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (i, member) in by_path.iter().enumerate() {
        if let Some(stem) = std::path::Path::new(&member.file)
            .file_stem()
            .and_then(|stem| stem.to_str())
        {
            names.entry(stem).or_default().push(i);
        }
    }

    let mut peers = HashSet::new();
    for group in names.into_values().filter(|group| group.len() >= 2) {
        for (offset, &a) in group.iter().enumerate() {
            for &b in &group[offset + 1..] {
                peers.insert((a, b));
            }
        }
        issues.push(CrowdIssue::NameCollision {
            files: group.iter().map(|&i| by_path[i].file.clone()).collect(),
        });
    }

    // Shared dependencies remain member similarity facts, never export evidence.
    // Group export overlaps losslessly by exact file set (symbol -> files -> files -> symbols)
    // so N files sharing one symbol produce 1 group issue instead of N*(N-1)/2 pairs.
    let mut files_by_symbol: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (i, member) in by_path.iter().enumerate() {
        if let Some(exports) = export_sets.get(&member.file) {
            for symbol in exports {
                files_by_symbol.entry(symbol.as_str()).or_default().push(i);
            }
        }
    }
    let mut symbols_by_file_set: BTreeMap<Vec<usize>, Vec<String>> = BTreeMap::new();
    for (symbol, indices) in files_by_symbol {
        if indices.len() >= 2 {
            symbols_by_file_set
                .entry(indices)
                .or_default()
                .push(symbol.to_string());
        }
    }
    for (indices, overlap) in symbols_by_file_set {
        for (offset, &a) in indices.iter().enumerate() {
            for &b in &indices[offset + 1..] {
                peers.insert((a, b));
            }
        }
        issues.push(CrowdIssue::ExportOverlap {
            files: indices.iter().map(|&i| by_path[i].file.clone()).collect(),
            overlap,
        });
    }

    // Compare only evidenced peers. Popularity is neither authority nor proof
    // of redundancy; the legacy underused field holds review candidates only.
    let mut comparisons: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (i, a) in by_path.iter().enumerate() {
        for (j, b) in by_path.iter().enumerate().skip(i + 1) {
            if !peers.contains(&(i, j)) {
                continue;
            }
            let (higher, lower) = if a.importer_count >= b.importer_count {
                (a, b)
            } else {
                (b, a)
            };
            if higher.importer_count >= 3 && lower.importer_count <= higher.importer_count / 3 {
                comparisons
                    .entry(higher.file.clone())
                    .or_default()
                    .push(lower.file.clone());
            }
        }
    }
    for (primary, mut underused) in comparisons {
        underused.sort();
        issues.push(CrowdIssue::UsageAsymmetry { primary, underused });
    }

    issues
}

/// Calculate crowd score (0-10, higher = more problematic)
fn calculate_crowd_score(issues: &[CrowdIssue]) -> f32 {
    let mut score = 0.0;

    // Score evidenced concerns, not the size of a functional association.
    score += issues.len() as f32 * 1.5;

    // Usage asymmetry adds to score
    for issue in issues {
        if let CrowdIssue::UsageAsymmetry { underused, .. } = issue {
            score += underused.len() as f32 * 0.5;
        }
    }

    score.min(10.0)
}

/// Infer the UI/architectural context type for a crowd based on pattern and file paths
fn infer_context_type(pattern: &str, members: &[CrowdMember]) -> Option<ContextType> {
    let pattern_lower = pattern.to_lowercase();

    // Collect all paths for additional signals
    let paths: Vec<&str> = members.iter().map(|m| m.file.as_str()).collect();
    let paths_lower: String = paths.join(" ").to_lowercase();

    // Rail/Navigation patterns
    if pattern_lower.contains("nav")
        || pattern_lower.contains("sidebar")
        || pattern_lower.contains("drawer")
        || pattern_lower.contains("rail")
        || pattern_lower.contains("menu")
        || pattern_lower.contains("toolbar")
        || paths_lower.contains("/nav/")
        || paths_lower.contains("/navigation/")
        || paths_lower.contains("/sidebar/")
    {
        return Some(ContextType::Rail);
    }

    // Modal/Dialog patterns
    if pattern_lower.contains("modal")
        || pattern_lower.contains("dialog")
        || pattern_lower.contains("popup")
        || pattern_lower.contains("overlay")
        || pattern_lower.contains("toast")
        || pattern_lower.contains("alert")
        || pattern_lower.contains("confirm")
        || paths_lower.contains("/modal/")
        || paths_lower.contains("/dialog/")
    {
        return Some(ContextType::Modal);
    }

    // Form patterns
    if pattern_lower.contains("form")
        || pattern_lower.contains("input")
        || pattern_lower.contains("field")
        || pattern_lower.contains("select")
        || pattern_lower.contains("picker")
        || pattern_lower.contains("checkbox")
        || pattern_lower.contains("radio")
        || pattern_lower.contains("textarea")
        || paths_lower.contains("/form/")
        || paths_lower.contains("/forms/")
        || paths_lower.contains("/inputs/")
    {
        return Some(ContextType::Form);
    }

    // List/Table patterns
    if pattern_lower.contains("list")
        || pattern_lower.contains("table")
        || pattern_lower.contains("grid")
        || pattern_lower.contains("row")
        || pattern_lower.contains("column")
        || pattern_lower.contains("data")
        || paths_lower.contains("/list/")
        || paths_lower.contains("/table/")
    {
        return Some(ContextType::List);
    }

    // Panel/Content patterns
    if pattern_lower.contains("panel")
        || pattern_lower.contains("card")
        || pattern_lower.contains("section")
        || pattern_lower.contains("content")
        || pattern_lower.contains("view")
        || pattern_lower.contains("page")
        || paths_lower.contains("/panel/")
        || paths_lower.contains("/cards/")
    {
        return Some(ContextType::Panel);
    }

    // State management patterns
    if pattern_lower.contains("hook")
        || pattern_lower.contains("store")
        || pattern_lower.contains("context")
        || pattern_lower.contains("state")
        || pattern_lower.contains("provider")
        || pattern_lower.contains("reducer")
        || pattern_lower.contains("atom")
        || paths_lower.contains("/hooks/")
        || paths_lower.contains("/store/")
        || paths_lower.contains("/stores/")
        || paths_lower.contains("/context/")
    {
        return Some(ContextType::State);
    }

    // API/Service patterns
    if pattern_lower.contains("api")
        || pattern_lower.contains("service")
        || pattern_lower.contains("client")
        || pattern_lower.contains("fetch")
        || pattern_lower.contains("request")
        || pattern_lower.contains("endpoint")
        || paths_lower.contains("/api/")
        || paths_lower.contains("/services/")
        || paths_lower.contains("/clients/")
    {
        return Some(ContextType::Api);
    }

    // Utility patterns
    if pattern_lower.contains("util")
        || pattern_lower.contains("helper")
        || pattern_lower.contains("common")
        || pattern_lower.contains("shared")
        || pattern_lower.contains("lib")
        || paths_lower.contains("/utils/")
        || paths_lower.contains("/helpers/")
        || paths_lower.contains("/lib/")
    {
        return Some(ContextType::Util);
    }

    // If no specific pattern matched, return None (will show as "other" if needed)
    None
}

/// Auto-detect all crowds in the codebase
pub fn detect_all_crowds(files: &[FileAnalysis]) -> Vec<Crowd> {
    detect_all_crowds_internal(files, None)
}

/// Auto-detect all crowds with transitive importer counting
pub fn detect_all_crowds_with_edges(files: &[FileAnalysis], edges: &[GraphEdge]) -> Vec<Crowd> {
    detect_all_crowds_internal(files, Some(edges))
}

fn detect_all_crowds_internal(files: &[FileAnalysis], edges: Option<&[GraphEdge]>) -> Vec<Crowd> {
    let patterns = detect_name_patterns(files);
    let ctx = CrowdContext::new(files, edges);

    patterns
        .into_iter()
        .map(|pattern| detect_crowd_in_context(files, &pattern, &ctx))
        .filter(|crowd| crowd.members.len() >= 2) // Only include actual crowds
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str) -> FileAnalysis {
        FileAnalysis {
            path: path.to_string(),
            ..Default::default()
        }
    }

    fn edge(from: &str, to: &str, label: &str) -> GraphEdge {
        GraphEdge {
            from: from.to_string(),
            to: to.to_string(),
            label: label.to_string(),
        }
    }

    #[test]
    fn shared_context_yields_the_same_crowds_as_per_pattern_detection() {
        // Two name patterns ("message", "widget") over one file set; the
        // barrel makes transitive and direct counts differ, so a context
        // reused across patterns must still carry the real per-file numbers.
        let files = vec![
            file("src/messageStore.ts"),
            file("src/messageList.ts"),
            file("src/messageItem.ts"),
            file("src/widgetPanel.ts"),
            file("src/widgetRail.ts"),
            file("src/widgetIcon.ts"),
            file("src/index.ts"),
        ];
        let edges = vec![
            edge("src/index.ts", "src/messageStore.ts", "reexport"),
            edge("app/a.ts", "src/index.ts", "import"),
            edge("app/b.ts", "src/index.ts", "import"),
            edge("app/c.ts", "src/messageList.ts", "import"),
            edge("app/d.ts", "src/widgetPanel.ts", "import"),
        ];

        let all = detect_all_crowds_with_edges(&files, &edges);
        assert!(
            all.iter().any(|c| c.pattern == "message") && all.iter().any(|c| c.pattern == "widget"),
            "expected both patterns, got {:?}",
            all.iter().map(|c| c.pattern.as_str()).collect::<Vec<_>>()
        );

        for crowd in &all {
            let single = detect_crowd_with_edges(&files, &crowd.pattern, &edges);
            assert_eq!(
                serde_json::to_value(crowd).unwrap(),
                serde_json::to_value(&single).unwrap(),
                "crowd for pattern {} diverged between shared and per-pattern context",
                crowd.pattern
            );
        }

        let message = all.iter().find(|c| c.pattern == "message").unwrap();
        let store = message
            .members
            .iter()
            .find(|m| m.file == "src/messageStore.ts")
            .unwrap();
        assert_eq!(
            store.importer_count, 2,
            "consumers reached through the barrel"
        );
        assert_eq!(
            store.importer_count_direct, 1,
            "only the barrel points at it directly"
        );
    }

    #[test]
    fn private_exports_do_not_trigger_export_overlap() {
        use crate::types::ExportSymbol;

        let mut priv_a = ExportSymbol::new("secretHelper".to_string(), "func", "named", Some(1));
        priv_a.access = "private".to_string();
        let mut priv_b = ExportSymbol::new("secretHelper".to_string(), "func", "named", Some(1));
        priv_b.access = "fileprivate".to_string();

        let files = vec![
            FileAnalysis {
                path: "src/whisperA.swift".to_string(),
                exports: vec![priv_a],
                ..Default::default()
            },
            FileAnalysis {
                path: "src/whisperB.swift".to_string(),
                exports: vec![priv_b],
                ..Default::default()
            },
        ];

        let crowd = detect_crowd(&files, "whisper");
        assert!(
            crowd
                .issues
                .iter()
                .all(|issue| !matches!(issue, CrowdIssue::ExportOverlap { .. })),
            "private/fileprivate exports must not collide: {:?}",
            crowd.issues
        );
    }

    #[test]
    fn export_overlap_groups_files_losslessly_without_quadratic_explosion() {
        use crate::types::ExportSymbol;

        let files: Vec<FileAnalysis> = (0..30)
            .map(|i| FileAnalysis {
                path: format!("src/whisper_{i:02}.rs"),
                exports: vec![ExportSymbol::new(
                    "sharedHelper".to_string(),
                    "function",
                    "named",
                    Some(1),
                )],
                ..Default::default()
            })
            .collect();

        let crowd = detect_crowd(&files, "whisper");
        let overlaps: Vec<_> = crowd
            .issues
            .iter()
            .filter_map(|issue| match issue {
                CrowdIssue::ExportOverlap { files, overlap } => Some((files, overlap)),
                _ => None,
            })
            .collect();
        assert_eq!(crowd.members.len(), 30);
        assert_eq!(overlaps.len(), 1);
        assert_eq!(overlaps[0].0.len(), 30);
        assert_eq!(overlaps[0].1, &vec!["sharedHelper".to_string()]);
    }
}
