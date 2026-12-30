//! Snapshot loading and watching for loctree LSP
//!
//! Loads the project snapshot through the library authority (`Snapshot::load`:
//! the per-checkout SQLite store, with legacy snapshot.json as a deprecated
//! fallback) and watches for changes.
//!
//! 𝚅𝚒𝚋𝚎𝚌𝚛𝚊𝚏𝚝𝚎𝚍. with AI Agents by Vetcoders ⓒ 2025-2026 Vetcoders

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use loctree::analyzer::cycles::{CycleCompilability, find_cycles_classified_with_lazy};
use loctree::analyzer::dead_parrots::{DeadFilterConfig, find_dead_exports};
use loctree::analyzer::twins::{ExactTwin, TwinSources};
use loctree::fs_utils::load_loctignore_dead_ok_globs;
use loctree::snapshot::Snapshot;
use tokio::sync::RwLock;

/// Snapshot state wrapper for async access
#[derive(Clone)]
pub struct SnapshotState {
    inner: Arc<RwLock<Option<LoadedSnapshot>>>,
    order: Arc<SnapshotOrder>,
}

#[derive(Default)]
struct SnapshotOrder {
    issued: AtomicU64,
    pending: AtomicU64,
}

/// Loaded snapshot with metadata
pub struct LoadedSnapshot {
    /// The parsed snapshot
    pub snapshot: Snapshot,
    /// Workspace root directory (for staleness checks and .loctignore resolution)
    pub workspace_root: PathBuf,
    /// Zero for legacy JSON. Cached titles live only as long as this graph.
    pub generation: u64,
    pub blast_titles: dashmap::DashMap<String, String>,
    requested_at: u64,
}

impl SnapshotState {
    /// Create a new empty snapshot state
    pub fn new() -> Self {
        Self {
            inner: Arc::new(RwLock::new(None)),
            order: Arc::new(SnapshotOrder::default()),
        }
    }

    /// Load snapshot from workspace root using loctree library API.
    ///
    /// Scans no longer read analysis results from files inside the scanned project.
    ///
    /// The synchronous `Snapshot::load()` call runs on a blocking thread via
    /// `spawn_blocking` to avoid stalling the async LSP event loop.
    pub async fn load(&self, workspace_root: &Path) -> Result<(), SnapshotError> {
        self.load_with_reclaimer(
            workspace_root,
            crate::memory::release_unused_allocator_memory,
        )
        .await
    }

    async fn load_with_reclaimer<F>(
        &self,
        workspace_root: &Path,
        reclaimer: F,
    ) -> Result<(), SnapshotError>
    where
        F: FnOnce() -> usize,
    {
        let requested_at = self.start_load();
        let pending = self.needs_query();
        let root = workspace_root.to_path_buf();
        let (snapshot, current) = tokio::task::spawn_blocking({
            let root = root.clone();
            move || {
                let mut snapshot = Snapshot::load(&root)?;
                let current = pending && !snapshot.is_stale(&root);
                // Requests use the fully hydrated graph. Only reading it from
                // disk needs to pin the checkout store.
                drop(snapshot.take_checkout_lease());
                Ok::<_, std::io::Error>((snapshot, current))
            }
        })
        .await
        .map_err(|e| SnapshotError::ReadError(root.clone(), format!("task join error: {}", e)))?
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => SnapshotError::NotFound(Snapshot::snapshot_path(&root)),
            std::io::ErrorKind::InvalidData => SnapshotError::InvalidCache(root.clone(), e),
            _ => SnapshotError::ReadError(root.clone(), e.to_string()),
        })?;

        let loaded = LoadedSnapshot {
            generation: snapshot.committed_generation().unwrap_or_default(),
            snapshot,
            workspace_root: root,
            blast_titles: Default::default(),
            requested_at,
        };
        let _ = self.install(loaded, current).await;

        // The previous snapshot and all deserialization temporaries have been
        // dropped by this point. Reclaim only the allocator pages they left
        // empty, after the new live snapshot is safely installed.
        let released = reclaimer();
        if released > 0 {
            tracing::debug!(
                allocator_bytes_released = released,
                "released unused allocator pages after snapshot load"
            );
        }

        Ok(())
    }

    pub(crate) fn start_load(&self) -> u64 {
        self.order.issued.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub(crate) fn require_query(&self) {
        self.order
            .pending
            .fetch_max(self.start_load(), Ordering::Release);
    }

    pub(crate) fn shares_state(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    pub(crate) fn needs_query(&self) -> bool {
        self.order.pending.load(Ordering::Acquire) != 0
    }

    /// A graph that must not replace the live one goes back to the caller.
    async fn install(
        &self,
        next: LoadedSnapshot,
        current: bool,
    ) -> Result<(), Box<LoadedSnapshot>> {
        let mut guard = self.inner.write().await;
        if !Self::may_replace(guard.as_ref(), &next).await {
            return Err(Box::new(next));
        }
        let requested_at = next.requested_at;
        *guard = Some(next);
        // Later requests only raise the number, so a failed exchange means
        // that a newer change still waits for its own scan.
        let pending = self.order.pending.load(Ordering::Acquire);
        if current && pending <= requested_at {
            let _ = self.order.pending.compare_exchange(
                pending,
                0,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }
        Ok(())
    }

    async fn may_replace(loaded: Option<&LoadedSnapshot>, next: &LoadedSnapshot) -> bool {
        if let Some(loaded) = loaded {
            let previous = loaded.snapshot.committed_revision();
            let incoming = next.snapshot.committed_revision();
            match (previous, incoming) {
                (Some(previous), Some(incoming))
                    if previous.index_id.is_some() && previous.index_id == incoming.index_id =>
                {
                    if previous.generation > incoming.generation
                        || (previous.generation == incoming.generation
                            && loaded.requested_at > next.requested_at)
                    {
                        return false;
                    }
                }
                (_, Some(incoming)) if previous != Some(incoming) => {
                    // Across indexes, check which index still owns the cache.
                    // This path is only needed on replacement or legacy upgrade.
                    let root = next.workspace_root.clone();
                    let revision =
                        tokio::task::spawn_blocking(move || checkout_revision(&root)).await;
                    if !matches!(revision, Ok(Ok(Some(on_disk))) if &on_disk == incoming) {
                        return false;
                    }
                }
                _ if loaded.requested_at > next.requested_at => return false,
                _ => {}
            }
        }
        true
    }

    /// A state that belongs to one reader and never receives updates.
    pub(crate) fn owned_by_reader(loaded: LoadedSnapshot) -> Self {
        Self {
            inner: Arc::new(RwLock::new(Some(loaded))),
            order: Arc::new(SnapshotOrder::default()),
        }
    }

    /// Install a completed scan in the selected destination. A drifting
    /// graph is only installed in a new state owned by its reader.
    pub(crate) async fn install_query(
        &self,
        workspace_root: &Path,
        mut snapshot: Snapshot,
        requested_at: u64,
    ) -> Result<(), Box<LoadedSnapshot>> {
        let lease = snapshot.take_checkout_lease();
        let generation = snapshot.committed_generation().unwrap_or_default();
        let installed = self
            .install(
                LoadedSnapshot {
                    snapshot,
                    workspace_root: workspace_root.to_path_buf(),
                    generation,
                    blast_titles: Default::default(),
                    requested_at,
                },
                true,
            )
            .await;
        drop(lease);
        crate::memory::release_unused_allocator_memory();
        installed
    }

    /// Reload snapshot from disk using the stored workspace root.
    pub async fn reload(&self) -> Result<(), SnapshotError> {
        let workspace_root = {
            let guard = self.inner.read().await;
            guard
                .as_ref()
                .map(|loaded| loaded.workspace_root.clone())
                .ok_or(SnapshotError::NotLoaded)?
        };
        self.load(&workspace_root).await
    }

    /// Get read access to the snapshot
    pub async fn get(&self) -> Option<tokio::sync::RwLockReadGuard<'_, Option<LoadedSnapshot>>> {
        let guard = self.inner.read().await;
        if guard.is_some() { Some(guard) } else { None }
    }

    /// Check if snapshot is loaded
    pub async fn is_loaded(&self) -> bool {
        self.inner.read().await.is_some()
    }

    /// Get the workspace root path (if snapshot is loaded).
    pub async fn workspace_root(&self) -> Option<PathBuf> {
        let guard = self.inner.read().await;
        guard.as_ref().map(|loaded| loaded.workspace_root.clone())
    }

    /// Get dead exports for a specific file using the loctree library dead export detection.
    ///
    /// Uses `find_dead_exports()` from the dead_parrots module — Tarjan-based analysis
    /// with confidence levels, suppression support, and `.loctignore` dead-ok globs.
    pub async fn dead_exports_for_file(&self, file_path: &str) -> Vec<DeadExportInfo> {
        let guard = self.inner.read().await;
        let Some(loaded) = guard.as_ref() else {
            return Vec::new();
        };

        let dead_ok_globs = load_loctignore_dead_ok_globs(&loaded.workspace_root);
        let config = DeadFilterConfig {
            dead_ok_globs,
            ..DeadFilterConfig::default()
        };

        let mut all_dead = find_dead_exports(&loaded.snapshot.files, true, None, config);
        loctree::suppressions::ReviewedView::for_root(&loaded.workspace_root).dead(&mut all_dead);

        all_dead
            .into_iter()
            .filter(|d| d.file.ends_with(file_path) || file_path.ends_with(&d.file))
            .map(|d| DeadExportInfo {
                symbol: d.symbol,
                line: d.line.unwrap_or(1),
                confidence: d.confidence,
                reason: d.reason,
            })
            .collect()
    }

    /// Get exact twins involving a specific file.
    ///
    /// Uses the shared root-aware twin detector and filters the results
    /// to twins where at least one location matches `file_path`.
    pub async fn twins_for_file(&self, file_path: &str) -> Vec<ExactTwin> {
        let guard = self.inner.read().await;
        let Some(loaded) = guard.as_ref() else {
            return Vec::new();
        };

        loctree::suppressions::ReviewedView::for_root(&loaded.workspace_root)
            .twins(
                &loaded.snapshot.files,
                false,
                None,
                &mut TwinSources::for_request(&loaded.snapshot, &loaded.workspace_root),
            )
            .into_iter()
            .filter(|twin| {
                twin.locations.iter().any(|loc| {
                    loc.file_path.ends_with(file_path) || file_path.ends_with(&loc.file_path)
                })
            })
            .collect()
    }

    /// Get cycles involving a specific file using Tarjan's SCC algorithm.
    ///
    /// Uses the canonical strict/lazy classifier. Node count is not a failure
    /// verdict; structural cycles retain their unverified execution outcome.
    pub async fn cycles_for_file(&self, file_path: &str) -> Vec<CycleInfo> {
        let guard = self.inner.read().await;
        let Some(loaded) = guard.as_ref() else {
            return Vec::new();
        };

        let edges: Vec<(String, String, String)> = loaded
            .snapshot
            .edges
            .iter()
            .map(|e| (e.from.clone(), e.to.clone(), e.label.clone()))
            .collect();

        let (strict, lazy) = find_cycles_classified_with_lazy(&edges);
        let view = loctree::suppressions::ReviewedView::for_root(&loaded.workspace_root);
        let cycles = strict
            .into_iter()
            .map(|cycle| {
                let kind = match cycle.compilability {
                    CycleCompilability::Breaking => "breaking",
                    CycleCompilability::Structural => "structural",
                    CycleCompilability::DiamondDependency => "diamond",
                };
                (cycle.nodes, kind)
            })
            .chain(lazy.into_iter().map(|cycle| (cycle.nodes, "lazy")));
        let normalized_target = normalize_path(file_path);

        cycles
            .filter(|(files, _)| !view.cycle_suppressed(files))
            .filter_map(|(files, kind)| {
                let current_file = files
                    .iter()
                    .find(|f| paths_match(&normalize_path(f), &normalized_target))
                    .cloned()?;

                let cycle_type = kind.to_string();

                let import_line = find_cycle_import_line(
                    &loaded.snapshot.files,
                    &loaded.snapshot.edges,
                    &files,
                    &current_file,
                );

                Some(CycleInfo {
                    files,
                    cycle_type,
                    import_line,
                })
            })
            .collect()
    }

    /// Find where a symbol is defined.
    ///
    /// This looks at:
    /// 1. Edges: if current file imports from another file, check if symbol matches edge label
    /// 2. Export index: if symbol name exists in export_index, find which file exports it
    /// 3. File exports: look through files to find exports matching the symbol name
    ///
    /// # Arguments
    /// * `current_file` - The file where the cursor is (for context on imports)
    /// * `symbol` - The symbol name to find definition for
    ///
    /// # Returns
    /// * `Some(DefinitionLocation)` if definition found
    /// * `None` if no definition found
    pub async fn find_definition(
        &self,
        current_file: &str,
        symbol: &str,
    ) -> Option<DefinitionLocation> {
        let guard = self.inner.read().await;
        let loaded = guard.as_ref()?;
        let snapshot = &loaded.snapshot;

        // Normalize file path for matching (strip leading ./ or /)
        let normalized_current = normalize_path(current_file);

        // Strategy 1: Look at edges from current file and match symbol with edge label
        for edge in &snapshot.edges {
            let edge_from = normalize_path(&edge.from);
            if paths_match(&edge_from, &normalized_current) {
                // Check if edge label matches symbol (edge.label contains the imported symbol)
                if edge.label == symbol || edge.label.contains(symbol) {
                    // Found an edge - now find the export line in target file
                    let target_file = &edge.to;
                    if let Some(line) = find_export_line_in_snapshot(snapshot, target_file, symbol)
                    {
                        return Some(DefinitionLocation {
                            file: target_file.clone(),
                            line,
                        });
                    }
                    // Even without exact line, return the target file at line 1
                    return Some(DefinitionLocation {
                        file: target_file.clone(),
                        line: 1,
                    });
                }
            }
        }

        // Strategy 2: Use export_index to find symbol
        if let Some(files) = snapshot.export_index.get(symbol)
            && let Some(file_path) = files.first()
        {
            if let Some(line) = find_export_line_in_snapshot(snapshot, file_path, symbol) {
                return Some(DefinitionLocation {
                    file: file_path.clone(),
                    line,
                });
            }
            return Some(DefinitionLocation {
                file: file_path.clone(),
                line: 1,
            });
        }

        // Strategy 3: Search all files' exports for the symbol
        for file in &snapshot.files {
            for export in &file.exports {
                if export.name == symbol {
                    return Some(DefinitionLocation {
                        file: file.path.clone(),
                        line: export.line.unwrap_or(1),
                    });
                }
            }
        }

        None
    }

    /// Find all references to a symbol exported from a file
    ///
    /// Returns a list of ReferenceInfo for all files that import the symbol.
    ///
    /// # Arguments
    /// * `file_path` - The file containing the export (can be relative or absolute)
    /// * `symbol` - The symbol name to find references for (optional, if None finds all importers)
    pub async fn find_references(
        &self,
        file_path: &str,
        symbol: Option<&str>,
    ) -> Vec<ReferenceInfo> {
        let guard = self.inner.read().await;
        let Some(loaded) = guard.as_ref() else {
            return Vec::new();
        };

        let mut references = Vec::new();

        // Normalize the file path for comparison
        let normalized_target = normalize_path(file_path);

        // Find all edges where this file is the "to" (imported) target
        for edge in &loaded.snapshot.edges {
            let edge_to_normalized = normalize_path(&edge.to);

            // Check if this edge points to our target file
            if paths_match(&normalized_target, &edge_to_normalized) {
                // If a symbol is specified, check if the edge label matches
                if let Some(sym) = symbol {
                    let label_contains_symbol = edge
                        .label
                        .split(',')
                        .map(|s: &str| s.trim())
                        .any(|s| s == sym || s == "*");

                    if !label_contains_symbol {
                        continue;
                    }
                }

                // Try to find the specific import line in the importing file
                let import_line = find_import_line(&loaded.snapshot.files, &edge.from, &edge.to);

                references.push(ReferenceInfo {
                    file: edge.from.clone(),
                    line: import_line.unwrap_or(0),
                });
            }
        }

        // Deduplicate references
        references.sort_by(|a, b| a.file.cmp(&b.file).then(a.line.cmp(&b.line)));
        references.dedup_by(|a, b| a.file == b.file && a.line == b.line);

        references
    }

    /// Find the export location for a symbol in a file
    ///
    /// Returns (file_path, line) if found
    pub async fn find_export_location(
        &self,
        file_path: &str,
        symbol: &str,
    ) -> Option<(String, usize)> {
        let guard = self.inner.read().await;
        let loaded = guard.as_ref()?;

        let normalized_target = normalize_path(file_path);

        // Find the file in the snapshot
        for file in &loaded.snapshot.files {
            let file_normalized = normalize_path(&file.path);
            if paths_match(&normalized_target, &file_normalized) {
                // Find the export
                for export in &file.exports {
                    if export.name == symbol {
                        return Some((file.path.clone(), export.line.unwrap_or(1)));
                    }
                }
            }
        }

        None
    }
}

/// Reference information for a symbol
#[derive(Debug, Clone)]
pub struct ReferenceInfo {
    /// File path where the reference occurs
    pub file: String,
    /// Line number (0 if unknown)
    pub line: usize,
}

/// Definition lookup result
#[derive(Debug, Clone)]
pub struct DefinitionLocation {
    /// Target file path (relative to project root)
    pub file: String,
    /// 1-based line number where symbol is defined
    pub line: usize,
}

/// Find the line number where a file imports another file
fn find_import_line(
    files: &[loctree::types::FileAnalysis],
    importer_path: &str,
    imported_path: &str,
) -> Option<usize> {
    let importer_normalized = normalize_path(importer_path);
    let imported_normalized = normalize_path(imported_path);

    // Find the importer file
    for file in files {
        let file_normalized = normalize_path(&file.path);
        if paths_match(&importer_normalized, &file_normalized) {
            // Find the import statement
            for import in &file.imports {
                if let Some(ref resolved) = import.resolved_path {
                    let resolved_normalized = normalize_path(resolved);
                    if paths_match(&imported_normalized, &resolved_normalized) {
                        return import.line;
                    }
                }
                // Also check source_raw for path matching
                let source_normalized = normalize_path(&import.source);
                if paths_match(&imported_normalized, &source_normalized) {
                    return import.line;
                }
            }
        }
    }

    None
}

/// Find the import line in a cycle for a specific file.
///
/// Tries to match the "next" file in cycle order first, then falls back to any
/// outgoing edge from `current_file` to another node in the same cycle.
fn find_cycle_import_line(
    files: &[loctree::types::FileAnalysis],
    edges: &[loctree::snapshot::GraphEdge],
    cycle_files: &[String],
    current_file: &str,
) -> Option<usize> {
    let current_normalized = normalize_path(current_file);
    let mut target_candidates = Vec::new();
    let mut seen_targets = HashSet::new();

    let mut push_target = |target: &str| {
        let normalized = normalize_path(target);
        if seen_targets.insert(normalized) {
            target_candidates.push(target.to_string());
        }
    };

    if let Some(idx) = cycle_files
        .iter()
        .position(|f| paths_match(&normalize_path(f), &current_normalized))
    {
        let next = &cycle_files[(idx + 1) % cycle_files.len()];
        push_target(next);
    }

    for edge in edges {
        if !paths_match(&normalize_path(&edge.from), &current_normalized) {
            continue;
        }
        if cycle_files
            .iter()
            .any(|f| paths_match(&normalize_path(f), &normalize_path(&edge.to)))
        {
            push_target(&edge.to);
        }
    }

    target_candidates
        .into_iter()
        .find_map(|target| find_import_line(files, current_file, &target))
}

/// Find the line number where a symbol is exported in a given file
fn find_export_line_in_snapshot(
    snapshot: &Snapshot,
    file_path: &str,
    symbol: &str,
) -> Option<usize> {
    let normalized_target = normalize_path(file_path);

    for file in &snapshot.files {
        let normalized_file = normalize_path(&file.path);
        if paths_match(&normalized_file, &normalized_target) {
            for export in &file.exports {
                if export.name == symbol {
                    return export.line;
                }
            }
        }
    }
    None
}

/// Normalize a file path by stripping leading ./ or /
fn normalize_path(path: &str) -> String {
    path.trim_start_matches("./")
        .trim_start_matches('/')
        .to_string()
}

/// Check if two normalized paths match (handles suffix matching for relative paths)
fn paths_match(a: &str, b: &str) -> bool {
    a == b || a.ends_with(b) || b.ends_with(a)
}

pub(crate) fn checkout_revision(
    root: &Path,
) -> std::io::Result<Option<loctree::snapshot_db::SnapshotRevision>> {
    loctree::snapshot_db::CheckoutStore::open_read_only(root)?
        .map(|store| store.revision())
        .transpose()
}

impl Default for SnapshotState {
    fn default() -> Self {
        Self::new()
    }
}

/// Dead export info for diagnostics
#[derive(Debug, Clone)]
pub struct DeadExportInfo {
    pub symbol: String,
    pub line: usize,
    pub confidence: String,
    pub reason: String,
}

/// Cycle info for diagnostics
#[derive(Debug, Clone)]
pub struct CycleInfo {
    pub files: Vec<String>,
    pub cycle_type: String,
    pub import_line: Option<usize>,
}

/// Snapshot loading errors
#[derive(Debug)]
pub enum SnapshotError {
    /// Snapshot file not found
    NotFound(PathBuf),
    /// Analysis from an incompatible generation or unreadable derived data.
    InvalidCache(PathBuf, std::io::Error),
    /// Error reading snapshot file
    ReadError(PathBuf, String),
    /// Error parsing snapshot JSON
    ParseError(PathBuf, String),
    /// Invalid path structure
    InvalidPath(PathBuf),
    /// Snapshot not yet loaded
    NotLoaded,
}

impl std::fmt::Display for SnapshotError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SnapshotError::NotFound(path) => {
                write!(
                    f,
                    "Snapshot not found at {:?}. Run `loct` to scan your project first.",
                    path
                )
            }
            SnapshotError::ReadError(path, e) => {
                write!(f, "Error reading snapshot {:?}: {}", path, e)
            }
            SnapshotError::InvalidCache(path, e) => {
                write!(f, "Invalid snapshot for {}: {e}", path.display())
            }
            SnapshotError::ParseError(path, e) => {
                write!(f, "Error parsing snapshot {:?}: {}", path, e)
            }
            SnapshotError::InvalidPath(path) => {
                write!(f, "Invalid snapshot path: {:?}", path)
            }
            SnapshotError::NotLoaded => {
                write!(f, "Snapshot not loaded")
            }
        }
    }
}

impl std::error::Error for SnapshotError {}

#[cfg(test)]
mod tests {
    use super::*;
    use loctree::snapshot::{GraphEdge, Snapshot, project_cache_dir};
    use loctree::types::{ExportSymbol, FileAnalysis, ImportEntry, ImportKind};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tempfile::TempDir;

    fn build_export(name: &str, line: usize) -> ExportSymbol {
        ExportSymbol {
            name: name.to_string(),
            kind: "function".to_string(),
            export_type: "named".to_string(),
            line: Some(line),
            params: Vec::new(),

            symbol_id: ::loctree::types::SymbolIdV1::default(),
            access: String::new(),
        }
    }

    /// Write snapshot using `Snapshot::save()` so it goes to the same cache
    /// location that `Snapshot::load()` looks at. This ensures consistency
    /// between save → load → reload cycles.
    fn write_snapshot(root: &Path, snapshot: &Snapshot) {
        snapshot.save(root).expect("save snapshot");
    }

    /// Clean up the global cache directories for a temp project root.
    /// Prevents test data from accumulating in `~/.cache/loctree/projects/`
    /// and (DB-first) `~/.cache/loctree/checkouts/`.
    fn cleanup_cache(root: &Path) {
        let cache_dir = project_cache_dir(root);
        let _ = std::fs::remove_dir_all(cache_dir);
        let _ = std::fs::remove_dir_all(loctree::snapshot_db::checkout_dir(root));
    }

    #[tokio::test]
    async fn a_refused_graph_still_answers_the_request_that_scanned_it() {
        let state = SnapshotState::new();
        let root = Path::new("/project");
        let graph = |name: &str| Snapshot::new(vec![name.to_string()]);
        let (slow, quick) = (state.start_load(), state.start_load());
        assert!(
            state
                .install_query(root, graph("quick"), quick)
                .await
                .is_ok()
        );
        let own = state
            .install_query(root, graph("slow"), slow)
            .await
            .expect_err("a slower request does not replace a later one");
        assert_eq!(own.snapshot.metadata.roots, ["slow"]);
        let reader = SnapshotState::owned_by_reader(*own);
        assert!(!reader.needs_query() && reader.is_loaded().await);
        let live = state.get().await.unwrap();
        assert_eq!(live.as_ref().unwrap().snapshot.metadata.roots, ["quick"]);
    }

    #[tokio::test]
    async fn snapshot_loads_and_reloads() {
        let temp = TempDir::new().expect("tempdir");
        let root = temp.path();
        let mut snapshot = Snapshot::new(vec![root.display().to_string()]);
        snapshot.files = vec![FileAnalysis {
            path: "src/lib.rs".to_string(),
            exports: vec![build_export("hello", 5)],
            ..Default::default()
        }];

        write_snapshot(root, &snapshot);

        let state = SnapshotState::new();
        state.load(root).await.expect("load snapshot");
        assert!(state.is_loaded().await);

        // Update snapshot with new export and save → overwrite in cache
        snapshot.files[0].exports.push(build_export("world", 10));
        write_snapshot(root, &snapshot);
        state.reload().await.expect("reload snapshot");

        cleanup_cache(root);
    }

    #[tokio::test]
    async fn snapshot_rejects_obsolete_analysis_generation_without_hydrating_file_facts() {
        let temp = TempDir::new().expect("project");
        let root = temp.path();
        let mut snapshot = Snapshot::new(vec![root.display().to_string()]);
        snapshot.files = vec![FileAnalysis {
            path: "lib.rs".into(),
            exports: vec![build_export("obsolete", 1)],
            ..Default::default()
        }];
        snapshot.metadata.analysis_generation.clear();
        write_snapshot(root, &snapshot);
        // DB-first: the publication is the per-checkout store, not snapshot.json.
        let path =
            loctree::snapshot_db::checkout_dir(root).join(loctree::snapshot_db::SNAPSHOT_DB_FILE);
        let before = std::fs::read(&path).expect("snapshot bytes");
        let state = SnapshotState::new();
        let error = state
            .load(root)
            .await
            .expect_err("must reject old semantics");
        assert!(error.to_string().contains("analysis generation"));
        assert!(!state.is_loaded().await);
        assert_eq!(std::fs::read(path).expect("unchanged snapshot"), before);
        cleanup_cache(root);
    }

    #[tokio::test]
    async fn snapshot_load_releases_unused_allocator_pages_after_swap() {
        static RECLAIMS: AtomicUsize = AtomicUsize::new(0);

        let temp = TempDir::new().expect("tempdir");
        let root = temp.path();
        let snapshot = Snapshot::new(vec![root.display().to_string()]);
        write_snapshot(root, &snapshot);

        RECLAIMS.store(0, Ordering::SeqCst);
        let state = SnapshotState::new();
        state
            .load_with_reclaimer(root, || RECLAIMS.fetch_add(1, Ordering::SeqCst))
            .await
            .expect("load snapshot");

        assert!(state.is_loaded().await);
        assert_eq!(RECLAIMS.load(Ordering::SeqCst), 1);
        cleanup_cache(root);
    }

    #[tokio::test]
    async fn finds_dead_exports_for_file() {
        let temp = TempDir::new().expect("tempdir");
        let root = temp.path();

        let mut snapshot = Snapshot::new(vec![root.display().to_string()]);
        snapshot.files = vec![FileAnalysis {
            path: "src/foo.rs".to_string(),
            exports: vec![build_export("Dead", 7)],
            ..Default::default()
        }];

        write_snapshot(root, &snapshot);

        let state = SnapshotState::new();
        state.load(root).await.expect("load snapshot");

        let dead = state.dead_exports_for_file("src/foo.rs").await;
        assert!(!dead.is_empty(), "Expected dead exports, found none");
        assert!(
            dead.iter().any(|d| d.symbol == "Dead"),
            "Expected 'Dead' symbol in dead exports: {:?}",
            dead.iter().map(|d| &d.symbol).collect::<Vec<_>>()
        );

        cleanup_cache(root);
    }

    #[tokio::test]
    async fn finds_cycles_for_file() {
        let temp = TempDir::new().expect("tempdir");
        let root = temp.path();

        let mut snapshot = Snapshot::new(vec![root.display().to_string()]);
        let mut a = FileAnalysis::new("src/a.rs".to_string());
        let mut import = ImportEntry::new("./b".to_string(), ImportKind::Static);
        import.resolved_path = Some("src/b.rs".to_string());
        import.line = Some(12);
        a.imports.push(import);
        snapshot.files = vec![a, FileAnalysis::new("src/b.rs".to_string())];
        snapshot.edges = vec![
            GraphEdge {
                from: "src/a.rs".to_string(),
                to: "src/b.rs".to_string(),
                label: "mod b".to_string(),
            },
            GraphEdge {
                from: "src/b.rs".to_string(),
                to: "src/a.rs".to_string(),
                label: "mod a".to_string(),
            },
        ];

        write_snapshot(root, &snapshot);

        let state = SnapshotState::new();
        state.load(root).await.expect("load snapshot");

        let cycles = state.cycles_for_file("src/a.rs").await;
        assert_eq!(cycles.len(), 1);
        assert_eq!(cycles[0].cycle_type, "structural");
        assert_eq!(cycles[0].import_line, Some(12));

        cleanup_cache(root);
    }

    #[tokio::test]
    async fn finds_twins_for_file() {
        let temp = TempDir::new().expect("tempdir");
        let root = temp.path();

        let mut snapshot = Snapshot::new(vec![root.display().to_string()]);
        snapshot.files = vec![
            FileAnalysis {
                path: "src/a.rs".to_string(),
                exports: vec![build_export("TwinFn", 10)],
                ..Default::default()
            },
            FileAnalysis {
                path: "src/b.rs".to_string(),
                exports: vec![build_export("TwinFn", 20)],
                ..Default::default()
            },
        ];

        std::fs::create_dir_all(root.join("src")).expect("src");
        std::fs::write(
            root.join("src/a.rs"),
            format!("{}pub fn TwinFn() {{}}\n", "\n".repeat(9)),
        )
        .expect("owned a");
        std::fs::write(
            root.join("src/b.rs"),
            format!("{}pub fn TwinFn() {{}}\n", "\n".repeat(19)),
        )
        .expect("owned b");
        write_snapshot(root, &snapshot);

        let state = SnapshotState::new();
        state.load(root).await.expect("load snapshot");

        let twins = state.twins_for_file("src/a.rs").await;
        assert_eq!(twins.len(), 1);
        assert_eq!(twins[0].name, "TwinFn");

        std::fs::write(
            root.join("src/a.rs"),
            format!("{}// owned comment\n", "\n".repeat(9)),
        )
        .expect("owned comment");
        assert!(
            state.twins_for_file("src/a.rs").await.is_empty(),
            "LSP seam must read its workspace, not process cwd"
        );
        cleanup_cache(root);
    }

    #[tokio::test]
    async fn finds_definition_via_export_index() {
        let temp = TempDir::new().expect("tempdir");
        let root = temp.path();

        let mut snapshot = Snapshot::new(vec![root.display().to_string()]);
        snapshot
            .export_index
            .insert("Foo".to_string(), vec!["src/foo.rs".to_string()]);
        snapshot.files = vec![FileAnalysis {
            path: "src/foo.rs".to_string(),
            exports: vec![build_export("Foo", 12)],
            ..Default::default()
        }];

        write_snapshot(root, &snapshot);

        let state = SnapshotState::new();
        state.load(root).await.expect("load snapshot");

        let def = state
            .find_definition("src/main.rs", "Foo")
            .await
            .expect("definition");
        assert_eq!(def.file, "src/foo.rs");
        assert_eq!(def.line, 12);

        cleanup_cache(root);
    }

    #[tokio::test]
    async fn finds_references_and_export_location() {
        let temp = TempDir::new().expect("tempdir");
        let root = temp.path();

        let mut snapshot = Snapshot::new(vec![root.display().to_string()]);
        snapshot.files = vec![FileAnalysis {
            path: "src/target.rs".to_string(),
            exports: vec![build_export("Thing", 3)],
            ..Default::default()
        }];
        snapshot.edges = vec![GraphEdge {
            from: "src/importer.rs".to_string(),
            to: "src/target.rs".to_string(),
            label: "Thing".to_string(),
        }];

        write_snapshot(root, &snapshot);

        let state = SnapshotState::new();
        state.load(root).await.expect("load snapshot");

        let refs = state.find_references("src/target.rs", Some("Thing")).await;
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].file, "src/importer.rs");

        let export_loc = state
            .find_export_location("src/target.rs", "Thing")
            .await
            .expect("export location");
        assert_eq!(export_loc.0, "src/target.rs");
        assert_eq!(export_loc.1, 3);

        cleanup_cache(root);
    }

    #[tokio::test]
    async fn reviewed_suppressions_reload_without_mutating_loaded_facts() {
        let temp = TempDir::new().expect("project");
        let root = temp.path();
        let mut snapshot = Snapshot::new(vec![root.display().to_string()]);
        for file in ["a.ts", "b.ts", "c.ts"] {
            std::fs::write(root.join(file), "export function invoice() {}\n").expect("source");
            snapshot.files.push(FileAnalysis {
                path: file.into(),
                exports: vec![build_export("invoice", 1)],
                ..Default::default()
            });
        }
        snapshot.edges = vec![
            GraphEdge {
                from: "a.ts".into(),
                to: "b.ts".into(),
                label: "import".into(),
            },
            GraphEdge {
                from: "b.ts".into(),
                to: "a.ts".into(),
                label: "import".into(),
            },
        ];
        write_snapshot(root, &snapshot);
        let state = SnapshotState::new();
        state.load(root).await.expect("load raw snapshot");
        assert_eq!(state.twins_for_file("a.ts").await.len(), 1);
        assert_eq!(state.cycles_for_file("a.ts").await.len(), 1);
        let mut rules = loctree::suppressions::Suppressions::default();
        rules.add(
            loctree::suppressions::SuppressionType::Twins,
            "invoice".into(),
            Some("a.ts".into()),
            None,
        );
        rules.add(
            loctree::suppressions::SuppressionType::DeadExport,
            "invoice".into(),
            Some("a.ts".into()),
            None,
        );
        rules.add(
            loctree::suppressions::SuppressionType::Circular,
            "a.ts -> b.ts".into(),
            None,
            None,
        );
        rules.save(root).expect("save reviewed rules");
        assert!(state.twins_for_file("a.ts").await.is_empty());
        let surviving = state.twins_for_file("b.ts").await;
        assert_eq!(surviving.len(), 1);
        assert_eq!(surviving[0].locations.len(), 2);
        assert!(state.cycles_for_file("a.ts").await.is_empty());
        assert!(state.dead_exports_for_file("a.ts").await.is_empty());
        assert!(
            state
                .find_export_location("a.ts", "invoice")
                .await
                .is_some(),
            "navigation retains reviewed source address"
        );
        let raw = state.inner.read().await;
        let loaded = raw.as_ref().expect("loaded");
        assert_eq!(loaded.snapshot.files[0].exports.len(), 1);
        assert_eq!(loaded.snapshot.edges.len(), 2);
        drop(raw);
        loctree::suppressions::Suppressions::default()
            .save(root)
            .expect("restore");
        assert_eq!(state.twins_for_file("a.ts").await.len(), 1);
        assert_eq!(state.cycles_for_file("a.ts").await.len(), 1);
        cleanup_cache(root);
    }

    #[test]
    fn normalize_and_match_paths() {
        let normalized = normalize_path("./src/lib.rs");
        assert_eq!(normalized, "src/lib.rs");
        assert!(paths_match("src/lib.rs", "/src/lib.rs"));
        assert!(paths_match("lib.rs", "src/lib.rs"));
    }
}
