//! File-level blast radius shared by CodeLens and hover.
//!
//! Use the hydrated graph for all counts. Another process may have
//! published a newer checkout store since this graph was loaded.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;

use loctree::snapshot::{GraphEdge, Snapshot};

/// Stop the closure walk here and render `M+`.
pub const TRANSITIVE_NODE_CAP: usize = 500;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlastSummary {
    pub direct: usize,
    pub tests: usize,
    /// `None` until CodeLens resolve or hover asks for the closure.
    pub transitive: Option<usize>,
    pub capped: bool,
}

pub fn format_blast(summary: &BlastSummary) -> String {
    let transitive = match summary.transitive {
        Some(count) if summary.capped => format!("{count}+"),
        Some(count) => count.to_string(),
        None => "…".to_string(),
    };
    format!(
        "{} · {transitive} transitive · {}",
        count_phrase(summary.direct, "direct importer", "direct importers"),
        count_phrase(summary.tests, "test", "tests"),
    )
}

fn count_phrase(count: usize, one: &str, many: &str) -> String {
    if count == 1 {
        format!("1 {one}")
    } else {
        format!("{count} {many}")
    }
}

/// `N` and `K`, plus `M` when `transitive` is set.
pub fn summarize(
    root: &Path,
    snapshot: &Snapshot,
    file_path: &str,
    transitive: bool,
) -> BlastSummary {
    let relative = Path::new(file_path)
        .strip_prefix(root)
        .ok()
        .and_then(Path::to_str);
    let rel = normalize(relative.unwrap_or(file_path));
    let edges = &snapshot.edges;
    let rel = rel.as_str();
    let direct_paths = distinct_importers(edges, rel);
    let tests = direct_paths
        .iter()
        .filter(|path| snapshot_file_is_test(snapshot, path))
        .count();
    let (transitive_count, capped) = if transitive {
        let (count, capped) = transitive_importers(edges, rel);
        (Some(count), capped)
    } else {
        (None, false)
    };
    BlastSummary {
        direct: direct_paths.len(),
        tests,
        transitive: transitive_count,
        capped,
    }
}

fn snapshot_file_is_test(snapshot: &Snapshot, path: &str) -> bool {
    snapshot
        .files
        .iter()
        .find(|file| paths_match(&file.path, path))
        .is_some_and(|file| file.is_test)
        || looks_like_test_path(path)
}

fn looks_like_test_path(path: &str) -> bool {
    let path = path.replace('\\', "/");
    path.contains("/tests/")
        || path.contains("/test/")
        || path.ends_with("_test.rs")
        || path.ends_with("_test.py")
        || path.ends_with(".test.ts")
        || path.ends_with(".test.js")
        || path.ends_with(".spec.ts")
        || path.ends_with(".spec.js")
}

fn distinct_importers(edges: &[GraphEdge], rel: &str) -> BTreeSet<String> {
    edges
        .iter()
        .filter(|edge| paths_match(&edge.to, rel) && !paths_match(&edge.from, rel))
        .map(|edge| normalize(&edge.from))
        .collect()
}

/// Importer closure size, excluding the file itself. Capped walks report
/// the number of nodes visited and `capped = true`.
pub fn transitive_importers(edges: &[GraphEdge], rel: &str) -> (usize, bool) {
    let rel = normalize(rel);
    let mut incoming: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for edge in edges {
        let from = normalize(&edge.from);
        let to = normalize(&edge.to);
        if from == to {
            continue;
        }
        incoming.entry(to).or_default().push(from);
    }
    let mut seen = BTreeSet::new();
    let mut queue: VecDeque<String> = incoming.get(&rel).cloned().unwrap_or_default().into();
    let mut capped = false;
    while let Some(node) = queue.pop_front() {
        if node == rel || !seen.insert(node.clone()) {
            continue;
        }
        if seen.len() > TRANSITIVE_NODE_CAP {
            seen.remove(&node);
            capped = true;
            break;
        }
        if let Some(next) = incoming.get(&node) {
            for pred in next {
                if !seen.contains(pred) {
                    queue.push_back(pred.clone());
                }
            }
        }
    }
    (seen.len(), capped)
}

pub fn normalize(path: &str) -> String {
    path.trim()
        .trim_start_matches("./")
        .trim_start_matches('/')
        .replace('\\', "/")
}

pub fn paths_match(left: &str, right: &str) -> bool {
    let left = normalize(left);
    let right = normalize(right);
    left == right || left.ends_with(&format!("/{right}")) || right.ends_with(&format!("/{left}"))
}

/// UTF-16 code units, which is what an LSP `Position.character` counts.
pub fn utf16_units(text: &str) -> u32 {
    u32::try_from(text.encode_utf16().count()).unwrap_or(u32::MAX)
}

/// 1-based UTF-16 column for a UTF-8 byte offset in `source`.
pub fn utf16_column(source: &str, byte_index: usize) -> usize {
    let byte_index = source.floor_char_boundary(byte_index);
    let line_start = source[..byte_index]
        .rfind('\n')
        .map_or(0, |index| index + 1);
    source[line_start..byte_index].encode_utf16().count() + 1
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edge(from: &str, to: &str) -> GraphEdge {
        GraphEdge {
            from: from.to_string(),
            to: to.to_string(),
            label: "sym".to_string(),
        }
    }

    #[test]
    fn closure_counts_direct_and_indirect_importers() {
        let edges = vec![
            edge("src/a.rs", "src/b.rs"),
            edge("src/b.rs", "src/c.rs"),
            edge("src/d.rs", "src/c.rs"),
        ];
        let (count, capped) = transitive_importers(&edges, "src/c.rs");
        assert_eq!(count, 3);
        assert!(!capped);
        let (direct_only, _) = transitive_importers(&edges, "src/b.rs");
        assert_eq!(direct_only, 1);
    }

    #[test]
    fn cap_renders_as_a_plus() {
        let summary = BlastSummary {
            direct: 2,
            tests: 1,
            transitive: Some(TRANSITIVE_NODE_CAP),
            capped: true,
        };
        let title = format_blast(&summary);
        assert!(title.contains("2 direct importers"));
        assert!(title.contains(&format!("{TRANSITIVE_NODE_CAP}+ transitive")));
        assert!(title.contains("1 test"));
        assert!(!title.contains("1 tests"));
    }

    #[test]
    fn unresolved_transitive_stays_a_placeholder() {
        let title = format_blast(&BlastSummary {
            direct: 0,
            tests: 0,
            transitive: None,
            capped: false,
        });
        assert_eq!(title, "0 direct importers · … transitive · 0 tests");
    }

    #[test]
    fn utf16_column_counts_code_units_not_bytes() {
        let source = "let café = 1;\n";
        let byte = source.find('=').expect("equals");
        // 'é' is two bytes and one UTF-16 code unit. The byte column is
        // larger than the LSP column.
        assert!(byte > utf16_column(source, byte) - 1);
        assert_eq!(utf16_column(source, 0), 1);
        assert_eq!(utf16_column("a😀", 2), 2);
    }
}
