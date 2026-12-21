//! Read-only query helpers over [`SymbolGraph`].
//!
//! Wave A shipped simple, correct, linear-scan implementations — enough to
//! back `find --where-symbol`, `slice`, and `impact` once Wave B populated
//! the graph. Wave C-1 makes `blast_radius` a transitive closure over a
//! reverse-edge adjacency map and adds the file-level consumer projection
//! that `slice` composes beside import consumers.

use super::{SymbolEdge, SymbolEdgeKind, SymbolGraph, SymbolId, SymbolNode, SymbolOccurrence};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;

/// Edge kinds that propagate blast radius — a change to the target symbol can
/// affect the source of any of these. Mirrors the `impact symbol` traversal
/// set from the C-family research (§4.4).
const BLAST_RADIUS_EDGES: &[SymbolEdgeKind] = &[
    SymbolEdgeKind::References,
    SymbolEdgeKind::Calls,
    SymbolEdgeKind::Overrides,
    SymbolEdgeKind::Conforms,
    SymbolEdgeKind::Implements,
    SymbolEdgeKind::Inherits,
    SymbolEdgeKind::Instantiates,
    SymbolEdgeKind::SelectorMessage,
    SymbolEdgeKind::NotificationObserve,
];

impl SymbolEdgeKind {
    /// Stable, wire-friendly label for a hop in a witness path
    /// (`calls`, `references`, `conforms`, ...). Kinds outside the
    /// blast-radius set fall back to `references`: they never reach a witness
    /// path, but a total function keeps callers free of `Option` plumbing.
    pub fn witness_label(self) -> &'static str {
        match self {
            SymbolEdgeKind::Calls => "calls",
            SymbolEdgeKind::Overrides => "overrides",
            SymbolEdgeKind::Conforms => "conforms",
            SymbolEdgeKind::Implements => "implements",
            SymbolEdgeKind::Inherits => "inherits",
            SymbolEdgeKind::Instantiates => "instantiates",
            SymbolEdgeKind::SelectorMessage => "selector_message",
            SymbolEdgeKind::NotificationObserve => "notification_observe",
            SymbolEdgeKind::Bridges => "bridges",
            _ => "references",
        }
    }
}

/// A blast-radius edge with both endpoints resolved to `(file, name)`.
///
/// `consumer_*` depends on `target_*`: changing the target can break the
/// consumer. Edges whose endpoints carry no defining file are dropped — a
/// witness path names files, so an unplaced symbol cannot be a hop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedSymbolEdge {
    pub consumer_file: String,
    pub consumer_name: String,
    pub target_file: String,
    pub target_name: String,
    pub kind: SymbolEdgeKind,
}

impl SymbolGraph {
    /// Every [`BLAST_RADIUS_EDGES`] edge whose two endpoints are placed in a
    /// file, as `(file, name)` pairs. Sorted, so a traversal built on top of
    /// it is deterministic. This is the C-family input of
    /// `crate::impact::deep_impact`; Rust / TS / Python symbols are not in
    /// this graph and come from the per-file analyses instead.
    pub fn resolved_blast_edges(&self) -> Vec<ResolvedSymbolEdge> {
        let nodes: HashMap<&SymbolId, &SymbolNode> =
            self.symbols.iter().map(|n| (&n.id, n)).collect();
        let mut out: Vec<ResolvedSymbolEdge> = Vec::new();
        for edge in &self.edges {
            if !BLAST_RADIUS_EDGES.contains(&edge.kind) {
                continue;
            }
            let (Some(from), Some(to)) = (nodes.get(&edge.from), nodes.get(&edge.to)) else {
                continue;
            };
            let (Some(from_file), Some(to_file)) = (from.file.as_ref(), to.file.as_ref()) else {
                continue;
            };
            out.push(ResolvedSymbolEdge {
                consumer_file: from_file.to_string_lossy().into_owned(),
                consumer_name: from.name.clone(),
                target_file: to_file.to_string_lossy().into_owned(),
                target_name: to.name.clone(),
                kind: edge.kind,
            });
        }
        out.sort_by(|a, b| {
            (
                &a.target_file,
                &a.target_name,
                &a.consumer_file,
                &a.consumer_name,
            )
                .cmp(&(
                    &b.target_file,
                    &b.target_name,
                    &b.consumer_file,
                    &b.consumer_name,
                ))
        });
        out.dedup();
        out
    }

    /// All symbols whose `name` matches exactly. Backs `find --where-symbol`.
    pub fn lookup(&self, name: &str) -> Vec<&SymbolNode> {
        self.symbols.iter().filter(|n| n.name == name).collect()
    }

    /// Resolve a node by its stable id.
    pub fn node(&self, id: &SymbolId) -> Option<&SymbolNode> {
        self.symbols.iter().find(|n| &n.id == id)
    }

    /// All occurrences (use sites) of a symbol.
    pub fn references(&self, id: &SymbolId) -> Vec<&SymbolOccurrence> {
        self.occurrences
            .iter()
            .filter(|o| &o.symbol_id == id)
            .collect()
    }

    /// Edges that *call* the given symbol (`Calls` edges targeting `id`).
    pub fn callers(&self, id: &SymbolId) -> Vec<&SymbolEdge> {
        self.edges
            .iter()
            .filter(|e| e.kind == SymbolEdgeKind::Calls && &e.to == id)
            .collect()
    }

    /// Transitive blast radius: the ids of symbols that depend on `id` —
    /// directly or through a chain — via any [`BLAST_RADIUS_EDGES`] relation.
    /// BFS over a reverse-edge adjacency map; result order is breadth-first
    /// (direct dependents first), deterministic for a given edge order.
    pub fn blast_radius(&self, id: &SymbolId) -> Vec<SymbolId> {
        let mut reverse: HashMap<&SymbolId, Vec<&SymbolId>> = HashMap::new();
        for edge in &self.edges {
            if BLAST_RADIUS_EDGES.contains(&edge.kind) {
                reverse.entry(&edge.to).or_default().push(&edge.from);
            }
        }

        let mut out: Vec<SymbolId> = Vec::new();
        let mut seen: HashSet<&SymbolId> = HashSet::new();
        seen.insert(id);
        let mut queue: VecDeque<&SymbolId> = VecDeque::new();
        queue.push_back(id);
        while let Some(current) = queue.pop_front() {
            for &dependent in reverse.get(current).into_iter().flatten() {
                if seen.insert(dependent) {
                    out.push(dependent.clone());
                    queue.push_back(dependent);
                }
            }
        }
        out
    }

    /// Files that *use* symbols defined in `file`, with the names they touch.
    /// Backed by post-resolution occurrences (Wave C-1), so a Swift file gets
    /// symbol consumers even when its import consumers are zero. Sorted by
    /// consumer path; names sorted and deduplicated per consumer.
    pub fn file_symbol_consumers(&self, file: &Path) -> Vec<(String, Vec<String>)> {
        let defined: HashMap<&SymbolId, &str> = self
            .symbols
            .iter()
            .filter(|n| n.file.as_deref() == Some(file))
            .map(|n| (&n.id, n.name.as_str()))
            .collect();
        if defined.is_empty() {
            return Vec::new();
        }

        let mut by_consumer: HashMap<String, Vec<String>> = HashMap::new();
        for occ in &self.occurrences {
            if occ.file == file {
                continue;
            }
            if let Some(name) = defined.get(&occ.symbol_id) {
                let names = by_consumer
                    .entry(occ.file.display().to_string())
                    .or_default();
                if !names.contains(&name.to_string()) {
                    names.push(name.to_string());
                }
            }
        }

        let mut out: Vec<(String, Vec<String>)> = by_consumer.into_iter().collect();
        for (_, names) in &mut out {
            names.sort();
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }
}
