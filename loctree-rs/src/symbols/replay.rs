//! Reconstruct the parser's inputs without retaining a second symbol graph.
//!
//! The snapshot's graph contains the resolved view. This small undo journal
//! records rewritten candidate names and owns candidates that had no binding.
//! Ordinary occurrences, symbols and import edges are never copied into it.

use std::collections::HashMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::resolve::{unresolved_id, unresolved_name};
use super::{FileSymbolSummary, SymbolGraph, SymbolId, SymbolOccurrence, SymbolProvenance};

/// Parser-prefix lengths and the minimal mutations needed to undo binding.
///
/// Tuple indices refer to the unmodified parser order (`dropped`) or the
/// surviving resolved occurrence order (`rewritten`). The latter vector is
/// never sorted during snapshot finalization.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyntaxReplay {
    pub(crate) symbol_count: usize,
    pub(crate) occurrence_count: usize,
    pub(crate) edge_count: usize,
    pub(crate) projection_files: Vec<PathBuf>,
    /// Post-resolution occurrence index and its original bare candidate name.
    pub(crate) rewritten: Vec<(usize, String)>,
    /// Original parser index and ownership of the unresolved occurrence.
    pub(crate) dropped: Vec<(usize, SymbolOccurrence)>,
}

/// Mark parser prefixes before importing compiler indexes or resolving names.
pub(crate) fn prepare(graph: &mut SymbolGraph) {
    graph.syntax_replay = Some(SyntaxReplay {
        symbol_count: graph.symbols.len(),
        occurrence_count: graph.occurrences.len(),
        edge_count: graph.edges.len(),
        projection_files: graph
            .file_projection
            .iter()
            .map(|projection| projection.file.clone())
            .collect(),
        rewritten: Vec::new(),
        dropped: Vec::new(),
    });
}

/// Remember names only for raw parser candidates; resolved ids overwrite them.
pub(super) fn candidates(graph: &SymbolGraph) -> Vec<(usize, String)> {
    let Some(replay) = &graph.syntax_replay else {
        return Vec::new();
    };
    graph
        .occurrences
        .iter()
        .take(replay.occurrence_count)
        .enumerate()
        .filter_map(|(index, occurrence)| {
            unresolved_name(&occurrence.symbol_id).map(|name| (index, name.to_string()))
        })
        .collect()
}

/// Remove unbound candidates from the query view while preserving replay facts.
pub(super) fn finish_resolution(graph: &mut SymbolGraph, candidates: Vec<(usize, String)>) {
    let Some(replay) = &mut graph.syntax_replay else {
        graph
            .occurrences
            .retain(|occurrence| unresolved_name(&occurrence.symbol_id).is_none());
        return;
    };
    let mut candidates = candidates.into_iter().peekable();
    let kept_count = graph
        .occurrences
        .iter()
        .filter(|occurrence| unresolved_name(&occurrence.symbol_id).is_none())
        .count();
    let mut kept = Vec::with_capacity(kept_count);
    replay
        .dropped
        .reserve_exact(graph.occurrences.len().saturating_sub(kept_count));
    for (index, occurrence) in std::mem::take(&mut graph.occurrences)
        .into_iter()
        .enumerate()
    {
        let candidate_name = if candidates.peek().is_some_and(|(at, _)| *at == index) {
            candidates.next().map(|(_, name)| name)
        } else {
            None
        };
        if unresolved_name(&occurrence.symbol_id).is_some() {
            if index < replay.occurrence_count {
                replay.dropped.push((index, occurrence));
            }
        } else {
            if let Some(name) = candidate_name {
                replay.rewritten.push((kept.len(), name));
            }
            kept.push(occurrence);
        }
    }
    graph.occurrences = kept;
}

/// Move the resolved graph back to parser facts for the next incremental scan.
///
/// Legacy graphs have no journal. Compiler indexes can also upgrade parser
/// nodes in place; those graphs require a parser refresh instead of claiming
/// that truncating appended compiler facts would undo the upgrade. Failure
/// leaves the supplied graph untouched.
pub(crate) fn restore_parser_graph(graph: &mut SymbolGraph) -> bool {
    let Some(replay) = graph.syntax_replay.as_ref() else {
        return false;
    };
    let Some(kept_count) = replay.occurrence_count.checked_sub(replay.dropped.len()) else {
        return false;
    };
    if replay.symbol_count > graph.symbols.len()
        || kept_count > graph.occurrences.len()
        || replay.edge_count > graph.edges.len()
        || graph.symbols[..replay.symbol_count]
            .iter()
            .any(|node| node.provenance != SymbolProvenance::TreeSitter)
        || replay
            .rewritten
            .iter()
            .any(|(index, _)| *index >= kept_count)
        || replay
            .dropped
            .iter()
            .any(|(index, _)| *index >= replay.occurrence_count)
        || replay.dropped.windows(2).any(|pair| pair[0].0 >= pair[1].0)
    {
        return false;
    }
    let replay = graph.syntax_replay.take().expect("validated journal");
    graph.symbols.truncate(replay.symbol_count);
    graph.edges.truncate(replay.edge_count);
    graph.occurrences.truncate(kept_count);
    for (index, name) in replay.rewritten {
        graph.occurrences[index].symbol_id = unresolved_id(&name);
    }
    let mut kept = std::mem::take(&mut graph.occurrences).into_iter();
    let mut dropped = replay.dropped.into_iter().peekable();
    let mut occurrences = Vec::with_capacity(replay.occurrence_count);
    for index in 0..replay.occurrence_count {
        let occurrence = if dropped.peek().is_some_and(|(at, _)| *at == index) {
            dropped.next().map(|(_, occurrence)| occurrence)
        } else {
            kept.next()
        };
        occurrences.push(occurrence.expect("validated occurrence counts"));
    }
    graph.occurrences = occurrences;

    // Resolution and deep import sort/merge projections. Reconstruct their
    // original parser order from the node prefix, without duplicating ids in
    // the journal. Parser projections only contained definitions.
    let mut defined: HashMap<PathBuf, Vec<SymbolId>> = HashMap::new();
    for node in &graph.symbols {
        if let Some(file) = &node.file {
            defined
                .entry(file.clone())
                .or_default()
                .push(node.id.clone());
        }
    }
    graph.file_projection = replay
        .projection_files
        .into_iter()
        .map(|file| FileSymbolSummary {
            defined: defined.remove(&file).unwrap_or_default(),
            referenced: Vec::new(),
            file,
        })
        .collect();
    graph.engines.clear();
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analyzer::c_family_syntax::analyze_c_family_file;
    use crate::symbols::resolve::resolve_cross_file;

    fn parser_graph(sources: &[(&str, &str)]) -> SymbolGraph {
        let mut graph = SymbolGraph::new();
        for (path, source) in sources {
            let Some(fragment) =
                analyze_c_family_file(source, path.to_string(), "swift").symbol_fragment
            else {
                continue;
            };
            graph.symbols.extend(fragment.symbols);
            graph.occurrences.extend(fragment.occurrences);
            graph.edges.extend(fragment.edges);
            graph.file_projection.extend(fragment.file_projection);
        }
        graph
    }

    #[test]
    fn journal_roundtrip_restores_parser_order_bound_and_unbound_candidates() {
        let mut graph = parser_graph(&[
            (
                "Z.swift",
                "import Foundation\nstruct Caller { func run() { Target(); Future() } }",
            ),
            ("A.swift", "struct Target {}"),
        ]);
        let original = graph.clone();
        prepare(&mut graph);
        resolve_cross_file(&mut graph, &HashMap::new());
        let replay = graph.syntax_replay.as_ref().expect("replay fixture");
        assert!(!replay.rewritten.is_empty());
        assert!(!replay.dropped.is_empty());
        assert!(
            graph
                .occurrences
                .iter()
                .all(|occurrence| { unresolved_name(&occurrence.symbol_id).is_none() })
        );
        let serialized = serde_json::to_string(&graph).expect("replay fixture");
        let mut loaded: SymbolGraph = serde_json::from_str(&serialized).expect("replay fixture");
        assert!(restore_parser_graph(&mut loaded));
        assert_eq!(loaded, original);
    }

    #[test]
    fn unresolved_candidates_survive_a_graph_without_definitions() {
        let mut graph = parser_graph(&[("Use.swift", "Future()")]);
        let original = graph.clone();
        assert!(graph.symbols.is_empty());
        assert!(!graph.occurrences.is_empty());
        prepare(&mut graph);
        resolve_cross_file(&mut graph, &HashMap::new());
        assert!(graph.occurrences.is_empty());
        assert!(
            !graph
                .syntax_replay
                .as_ref()
                .expect("replay fixture")
                .dropped
                .is_empty()
        );
        assert!(restore_parser_graph(&mut graph));
        assert_eq!(graph, original);
    }

    #[test]
    fn compiler_upgrade_requires_reparse_and_preserves_input_on_failure() {
        let mut graph = parser_graph(&[("A.swift", "struct A {}")]);
        prepare(&mut graph);
        graph.symbols[0].provenance = SymbolProvenance::IndexStore;
        let before = graph.clone();
        assert!(!restore_parser_graph(&mut graph));
        assert_eq!(graph, before);
        graph.syntax_replay = None;
        assert!(!restore_parser_graph(&mut graph));
    }
}
