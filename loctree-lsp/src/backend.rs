//! LSP Backend implementation for loctree
//!
//! Provides lifecycle handlers and document synchronization for the LSP server.
//!
//! 𝚅𝚒𝚋𝚎𝚌𝚛𝚊𝚏𝚝𝚎𝚍. with AI Agents by Vetcoders ⓒ 2025-2026 Vetcoders

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use dashmap::DashMap;
use loctree::snapshot::Snapshot;
use notify::Watcher;
use tokio::sync::{RwLock, watch as tokio_watch};
use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::*;
use tower_lsp::{Client, LanguageServer};

use crate::actions;
use crate::aicx as aicx_handler;
use crate::aicx::{AicxParams, AicxResponse};
use crate::ast_query::{self as ast_query_handler, AstQueryParams, AstQueryResponse};
use crate::blast;
use crate::body::{BodyParams, BodyResponse};
use crate::code_lens;
use crate::context_atlas::{self, ContextAtlasParams, ContextAtlasResponse};
use crate::context_pack::{self, ContextPackParams, ContextPackResponse};
use crate::diagnostic_codes::DiagnosticCode;
use crate::diagnostics;
use crate::diff::{self as diff_handler, DiffParams, DiffResponse, DiffSession};
use crate::find::{self, FindParams, FindResponse};
use crate::follow::{self, FollowParams, FollowResponse};
use crate::health::{self, HealthParams, HealthResponse};
use crate::impact::{self, ImpactParams, ImpactResponse};
use crate::live_ast::{
    self, LiveAstStore, LoctreeDocumentChanged, LoctreeSymbolChanged, SymbolMetadata,
};
use crate::navigation::get_word_at_position;
use crate::protocol::{ResponseIdentity, chunk_size_from_options, code_lens_from_options};
use crate::semantic::{self as semantic_handler, SemanticParams, SemanticResponse};
use crate::slice::{self, SliceParams, SliceResponse};
use crate::snapshot::SnapshotState;
use crate::symbol_context::{self, SymbolContextParams, SymbolContextResponse};
use crate::watcher::{
    LoctreeScanProgress, PendingRescans, RescanBackoff, RescanFailureReason, ScanPhase,
    ScanProgress, ScanStats, WatcherConfig, WatcherInputs, config_from_options,
};
use crate::workspaces::{
    self, WorkspaceInfo, WorkspaceMode, WorkspaceRegistry, WorkspacesParams, WorkspacesResponse,
    max_depth_from_options,
};
use loctree::types::SymbolIdV1;

pub fn server_info() -> ServerInfo {
    ServerInfo {
        name: "Loctree Language Server".to_string(),
        version: Some(crate::BUILD_VERSION.to_string()),
    }
}

/// Build a capability advertisement for a `loctree/*` request whose
/// params type derives [`schemars::JsonSchema`].
///
/// The result carries `available: true` plus a `requestSchema` field
/// holding the JSON Schema for the params type — editor-side LSP APIs
/// (JetBrains LSP, vscode-languageclient typed bindings, custom client
/// builders) can use it to render typed forms / validate calls without
/// having to ship duplicate type definitions.
fn request_capability(schema: schemars::Schema) -> serde_json::Value {
    serde_json::json!({
        "available": true,
        "requestSchema": schema,
    })
}

/// Same as [`request_capability`] but folds an `extras` object into
/// the resulting capability map. Used by namespaces that publish
/// per-handler metadata alongside the schema (e.g. `loctree/follow`'s
/// implemented-vs-stub scope split, `loctree/find` and `loctree/aicx`'s
/// `symbol_id_version`, `loctree/semantic`'s scope deferral table).
fn request_capability_with(
    schema: schemars::Schema,
    extras: serde_json::Value,
) -> serde_json::Value {
    let mut base = request_capability(schema);
    if let (Some(map), serde_json::Value::Object(extra_map)) = (base.as_object_mut(), extras) {
        for (k, v) in extra_map {
            map.insert(k, v);
        }
    }
    base
}

pub fn server_capabilities(
    document_changed_capability: serde_json::Value,
    code_lens_enabled: bool,
) -> ServerCapabilities {
    let symbol_id_version = serde_json::json!({
        "symbol_id_version": loctree::types::SymbolIdV1::VERSION,
    });
    ServerCapabilities {
        text_document_sync: Some(TextDocumentSyncCapability::Options(
            TextDocumentSyncOptions {
                open_close: Some(true),
                // INCREMENTAL sync — `did_change` now
                // translates each `TextDocumentContentChangeEvent` into a
                // tree-sitter `InputEdit` and feeds them to
                // `Parsers::parse_incremental`. Range-less events still
                // fall back to full reparse via `LiveAstStore::update`.
                change: Some(TextDocumentSyncKind::INCREMENTAL),
                save: Some(TextDocumentSyncSaveOptions::SaveOptions(SaveOptions {
                    include_text: Some(true),
                })),
                ..Default::default()
            },
        )),
        // Blast-radius hover is Loctree's own surface. It answers on the file
        // header and on top-level exports, and it does not replace semantic hover.
        hover_provider: Some(HoverProviderCapability::Simple(true)),
        // Do NOT advertise pull diagnostics. tower-lsp 0.20 does not route
        // textDocument/diagnostic or workspace/diagnostic to a handler, so
        // advertising `diagnostic_provider` made clients pull every ~2s and get
        // a flood of -32601 "Method not found" errors. Diagnostics are delivered
        // via the PUSH model (`client.publish_diagnostics` on open/change/save/
        // refresh), which works without this capability. The `diagnostic` pull
        // handler was removed for the same reason — re-add it alongside a
        // tower-lsp upgrade if pull diagnostics ever become routable.
        diagnostic_provider: None,
        code_action_provider: Some(CodeActionProviderCapability::Simple(true)),
        // Code lenses are OPT-IN, disabled by default: advertising them
        // unconditionally clutters the gutter alongside the real language
        // server's lenses. The feature is loctree-additive (not a masquerade),
        // so the `code_lens` trait handler stays wired and works whenever the
        // client opts in via `initializationOptions.codeLens = true`.
        code_lens_provider: code_lens_enabled.then_some(CodeLensOptions {
            resolve_provider: Some(true),
        }),
        // Go-to-Definition intentionally not advertised: VS Code's native
        // "Go to Definition" implies a SEMANTIC resolution from the language
        // server (rust-analyzer / tsserver / pyright / gopls), which do it
        // better. Loctree's definition is a snapshot-graph lookup and must not
        // compete on the mainstream languages. The `goto_definition` trait
        // method remains as a valid (now unadvertised) handler. Same class of
        // false-semantic-duplicate as `references_provider` below.
        definition_provider: None,
        // References intentionally not advertised: VS Code's native "Find All
        // References" implies SEMANTIC references (rust-analyzer territory).
        // Loctree serves literal occurrences and must not masquerade as a
        // semantic provider — that data lives in the Context Pill ("used by /
        // literal occurrences"). The `references` trait method remains as a
        // valid (now unadvertised) handler.
        references_provider: None,
        // Intentionally advertise an EMPTY command list. The server still
        // handles `workspace/executeCommand` for OPEN_ATLAS_CARD_COMMAND (see
        // `execute_command` below), but editor wrappers register that command
        // themselves for custom UX (the VS Code extension opens the returned
        // card file). Advertising it here makes vscode-languageclient's
        // ExecuteCommandFeature ALSO register it, colliding with the wrapper
        // ("command 'loctree.openAtlasCard' already exists") and crashing client
        // init. Keeping the list empty lets the wrapper own the command while
        // the server keeps serving the request.
        execute_command_provider: Some(ExecuteCommandOptions {
            commands: vec![],
            work_done_progress_options: WorkDoneProgressOptions::default(),
        }),
        experimental: Some(serde_json::json!({
            "loctree/refresh": { "available": true },
            "loctree/status": { "available": true },
            "loctree/scanProgress": { "available": true },
            "loctree/contextAtlas": request_capability(
                schemars::schema_for!(ContextAtlasParams)
            ),
            "loctree/contextPack": request_capability(
                schemars::schema_for!(ContextPackParams)
            ),
            "loctree/openAtlasCard": { "available": true },
            // Split advertised vocabulary from the
            // actually-wired subset so clients can probe without round-tripping.
            "loctree/follow": request_capability_with(
                schemars::schema_for!(FollowParams),
                serde_json::json!({
                    "scopes": follow::SUPPORTED_SCOPES,
                    "implemented_scopes": follow::IMPLEMENTED_SCOPES,
                    "stub_scopes": follow::STUB_SCOPES,
                    "stub_reason": {
                        "trace": "Use `loct trace --handler <name>` to trace a handler."
                    }
                }),
            ),
            "loctree/body": request_capability(schemars::schema_for!(BodyParams)),
            "loctree/symbolContext": request_capability(
                schemars::schema_for!(SymbolContextParams)
            ),
            "loctree/slice": request_capability(schemars::schema_for!(SliceParams)),
            "loctree/impact": request_capability(schemars::schema_for!(ImpactParams)),
            "loctree/find": request_capability_with(
                schemars::schema_for!(FindParams),
                symbol_id_version.clone(),
            ),
            "loctree/health": request_capability(schemars::schema_for!(HealthParams)),
            "loctree/workspaces": request_capability(
                schemars::schema_for!(WorkspacesParams)
            ),
            "loctree/diff": request_capability(schemars::schema_for!(DiffParams)),
            "loctree/semantic": request_capability_with(
                schemars::schema_for!(SemanticParams),
                serde_json::json!({
                    "supported_scopes": ["file", "project"],
                    "deferred_scopes": ["symbol"],
                    "deferral_reason": {
                        "symbol": "Symbol scope requires stable byte-range identifiers."
                    }
                }),
            ),
            "loctree/aicx": request_capability_with(
                schemars::schema_for!(AicxParams),
                symbol_id_version,
            ),
            "loctree/documentChanged": document_changed_capability,
            "loctree/symbolChanged": live_ast::symbol_changed_capability_json(),
            "loctree/astQuery": ast_query_handler::capability_json(),
        })),
        ..Default::default()
    }
}

pub fn initialize_result(
    document_changed_capability: serde_json::Value,
    code_lens_enabled: bool,
) -> InitializeResult {
    InitializeResult {
        server_info: Some(server_info()),
        capabilities: server_capabilities(document_changed_capability, code_lens_enabled),
    }
}

pub fn static_initialize_result() -> InitializeResult {
    // The static / `--capabilities` view shows the default-off surface:
    // code lenses are opt-in (see `code_lens_from_options`).
    initialize_result(LiveAstStore::new().capability_json(), false)
}

#[derive(Clone)]
struct WatcherWake {
    pending: PendingRescans,
    wake: tokio::sync::mpsc::Sender<()>,
    status_reload: bool,
}

/// Loctree LSP backend state
pub struct Backend {
    /// LSP client for sending notifications/responses
    client: Client,
    /// Document content cache (uri -> content)
    documents: Arc<DashMap<Url, String>>,
    /// Cached diagnostics per document URI
    cached_diagnostics: Arc<DashMap<Url, Vec<Diagnostic>>>,
    /// Bounded LRU cache for literal scans — avoids re-reading the whole
    /// workspace from disk on repeated hover / "Load more" over the same query.
    literal_cache: find::LiteralScanCache,
    /// Workspace root path
    workspace_root: RwLock<Option<String>>,
    /// Loaded snapshot state for the **root workspace**.
    ///
    /// Canonical handle for the LSP root —
    /// every doc-sync, navigation, and diagnostics path that does not
    /// carry a `project` field still goes here. Sub-projects discovered
    /// under the root live in the bounded [`Self::workspaces`] registry.
    /// There is exactly one snapshot per addressable workspace; the root
    /// is intentionally not duplicated into the evictable map.
    snapshot: SnapshotState,
    /// Cheap discovered-path inventory plus bounded LRU snapshot residency.
    /// The root snapshot stays pinned in [`Self::snapshot`] and is included in
    /// this registry's count/byte accounting without being evictable.
    workspaces: Arc<RwLock<WorkspaceRegistry>>,
    /// Startup classification. Mega-roots never load or watch the container
    /// root; only routed subprojects become resident.
    workspace_mode: RwLock<WorkspaceMode>,
    /// Discovery depth honored at `initialized`. Default
    /// [`workspaces::DEFAULT_MAX_DEPTH`]; clamped to
    /// [`workspaces::MAX_DEPTH_CEILING`].
    workspaces_max_depth: RwLock<usize>,
    /// Per-workspace diff history. Keyed by canonical
    /// project root (the same key as [`Self::workspaces`] plus the LSP
    /// root). Tracks the previous-scan and last-query
    /// snapshots so `loctree/diff` can compute session-local deltas
    /// without re-running the analyzer.
    diff_sessions: Arc<RwLock<HashMap<PathBuf, Arc<RwLock<DiffSession>>>>>,
    /// Default chunk size from initializationOptions,
    /// reused by `scope=project` paginator.
    default_chunk_size: RwLock<usize>,
    /// Watcher configuration parsed from `initializationOptions`.
    watcher_config: RwLock<WatcherConfig>,
    /// Handle to the spawned watcher task. `None` until the
    /// watcher starts, dropped on `shutdown`.
    watcher_task: RwLock<Option<tokio::task::JoinHandle<()>>>,
    /// Feed observed publications into the same coalescer as filesystem events.
    watcher_reload: RwLock<Option<WatcherWake>>,
    /// Dynamic filesystem subscription control. Used only after the watcher
    /// task starts; mega-root LRU transitions send their new resident scope.
    watcher_scope_tx: RwLock<Option<tokio_watch::Sender<BTreeSet<PathBuf>>>>,
    /// per-URI live tree-sitter cache for open JS/TS/TSX
    /// documents. Populated on `did_open` / `did_change`, drained on
    /// `did_close`. Consumed by [`Self::ast_query`] before it falls
    /// back to the on-disk reparse path.
    live_ast: LiveAstStore,
    /// per-URI symbol tracker. Keyed by document URI;
    /// inner map keys symbols by [`SymbolIdV1`] (`<file>::<symbol>`)
    /// for back-compat with the v1 wire contract. The cache feeds the
    /// `loctree/symbolChanged` diff classifier on every INCREMENTAL
    /// `did_change`, so consumers see at most one notification per
    /// edit transaction.
    symbol_tracker: Arc<RwLock<HashMap<Url, HashMap<SymbolIdV1, SymbolMetadata>>>>,
    /// RSS sentinel task (see [`Self::spawn_rss_sentinel`]). `None` until
    /// `initialized`, aborted on `shutdown`.
    rss_sentinel_task: RwLock<Option<tokio::task::JoinHandle<()>>>,
    /// Save-driven single-flight refresh. Typing never touches it.
    refresh: crate::refresh::RefreshCoordinator,
    refresh_task: RwLock<Option<tokio::task::JoinHandle<()>>>,
    /// Per-client diagnostic severity. Not a process-global env flag.
    severity: Arc<RwLock<crate::diagnostics::SeverityPolicy>>,
}

impl Backend {
    /// Create a new Backend instance with no pinned workspace root.
    ///
    /// The workspace root is discovered from the LSP `initialize`
    /// handshake. This is the long-standing editor-driven path.
    pub fn new(client: Client) -> Self {
        Self::with_optional_root(client, None)
    }

    /// Create a Backend with a workspace root pinned at startup.
    ///
    /// Used by `loct watch --lsp` (via `--root`) so the server has a
    /// workspace root before any LSP `initialize` arrives — the watch
    /// co-process may never receive one. A later `initialize` carrying a
    /// `rootUri` will NOT override this pin; see
    /// [`LanguageServer::initialize`].
    pub fn with_root(client: Client, root: PathBuf) -> Self {
        Self::with_optional_root(client, Some(root.to_string_lossy().to_string()))
    }

    /// Shared constructor. `root` pre-populates [`Self::workspace_root`]
    /// synchronously (no async lock acquisition), which is why the pin is
    /// stored as a plain field init rather than written through the lock.
    fn with_optional_root(client: Client, root: Option<String>) -> Self {
        if let Some(ref pinned) = root {
            tracing::info!("Workspace root pinned via --root: {}", pinned);
        }
        Self {
            client,
            documents: Arc::new(DashMap::new()),
            cached_diagnostics: Arc::new(DashMap::new()),
            literal_cache: find::LiteralScanCache::new(),
            workspace_root: RwLock::new(root),
            snapshot: SnapshotState::new(),
            workspaces: Arc::new(RwLock::new(WorkspaceRegistry::new(
                workspaces::residency_config_from_options(None),
            ))),
            workspace_mode: RwLock::new(WorkspaceMode::Standard),
            workspaces_max_depth: RwLock::new(workspaces::DEFAULT_MAX_DEPTH),
            diff_sessions: Arc::new(RwLock::new(HashMap::new())),
            default_chunk_size: RwLock::new(crate::protocol::DEFAULT_CHUNK_SIZE),
            watcher_config: RwLock::new(WatcherConfig::default()),
            watcher_task: RwLock::new(None),
            watcher_reload: RwLock::new(None),
            watcher_scope_tx: RwLock::new(None),
            live_ast: LiveAstStore::new(),
            symbol_tracker: Arc::new(RwLock::new(HashMap::new())),
            rss_sentinel_task: RwLock::new(None),
            refresh: crate::refresh::RefreshCoordinator::new(),
            refresh_task: RwLock::new(None),
            severity: Arc::new(RwLock::new(crate::diagnostics::SeverityPolicy::default())),
        }
    }

    /// Borrow the per-document live AST store. Used by tests to seed
    /// the cache and by the LSP backend to share a single registry
    /// across handlers.
    #[cfg(test)]
    pub fn live_ast(&self) -> &LiveAstStore {
        &self.live_ast
    }

    /// Select the root or a discovered workspace before consulting its graph.
    async fn routed_snapshot(&self, project: Option<&Path>) -> Result<SnapshotState> {
        if project.is_none() {
            return Ok(self.root_query_snapshot().await);
        }
        let target = self.routed_root(project).await?;
        let root = self.workspace_root_path().await;
        let Some(target) = target.filter(|target| {
            root.as_ref()
                .is_none_or(|root| workspaces::canonicalize(root) != *target)
        }) else {
            return Ok(self.root_query_snapshot().await);
        };
        let resident = self.workspaces.write().await.touch(&target);
        let state = match resident {
            Some(state) => Some(state),
            None => self.hydrate_workspace(&target, false).await,
        };
        match state {
            Some(state) => Ok(self.query_snapshot(&target, state).await),
            None => Ok(SnapshotState::new()),
        }
    }

    async fn root_query_snapshot(&self) -> SnapshotState {
        let state = self.snapshot.clone();
        match self.workspace_root_path().await {
            Some(root) => {
                self.query_snapshot(&workspaces::canonicalize(&root), state)
                    .await
            }
            None => state,
        }
    }

    async fn query_snapshot(&self, root: &Path, state: SnapshotState) -> SnapshotState {
        if !state.needs_query()
            && let Some(watcher) = self.watcher_reload.read().await.clone()
        {
            let removed_store = |loaded: &crate::snapshot::LoadedSnapshot| {
                loaded.snapshot.committed_revision().is_some()
                    && !loctree::snapshot_db::checkout_dir(root)
                        .join(loctree::snapshot_db::SNAPSHOT_DB_FILE)
                        .is_file()
            };
            if watcher.pending.has_source_change(root)
                || state
                    .get()
                    .await
                    .is_some_and(|guard| guard.as_ref().is_some_and(removed_store))
            {
                state.require_query();
            }
        }
        if !state.needs_query() {
            return state;
        }
        let requested_at = state.start_load();
        match run_scan(root).await {
            Ok(completion) => {
                if let Some(warning) = completion.snapshot.scan_warning() {
                    self.client.log_message(MessageType::WARNING, warning).await;
                    let reply = SnapshotState::new();
                    let _ = reply
                        .install_query(root, completion.snapshot, reply.start_load())
                        .await;
                    reply
                } else {
                    match state
                        .install_query(root, completion.snapshot, requested_at)
                        .await
                    {
                        Err(own) if state.needs_query() => {
                            // The live graph is ahead of this scan but not yet
                            // current. The scan still answers its own request.
                            SnapshotState::owned_by_reader(*own)
                        }
                        Ok(()) if state.shares_state(&self.snapshot) => {
                            self.refresh.request_reload(root.to_path_buf());
                            self.spawn_refresh_worker().await;
                            state
                        }
                        _ => state,
                    }
                }
            }
            Err(error) => {
                self.client
                    .log_message(
                        MessageType::WARNING,
                        format!("loctree snapshot unavailable: {error}"),
                    )
                    .await;
                SnapshotState::new()
            }
        }
    }

    /// Load one discovered subproject, insert it into the residency LRU, and
    /// re-arm mega-root watcher subscriptions after any load/evict transition.
    async fn hydrate_workspace(&self, target: &Path, eager: bool) -> Option<SnapshotState> {
        let estimated_before_load = workspaces::estimated_snapshot_bytes(target);
        if eager
            && !self
                .workspaces
                .read()
                .await
                .can_eager_load(estimated_before_load)
        {
            return None;
        }

        let state = SnapshotState::new();
        if let Err(err) = state.load(target).await {
            tracing::warn!(
                "loctree-lsp: sub-workspace {} load failed: {}",
                target.display(),
                err
            );
            return None;
        }

        let estimated_bytes = workspaces::estimated_snapshot_bytes(target);
        let (selected, evicted) = {
            let mut registry = self.workspaces.write().await;
            // A concurrent request may have completed the same hydration first.
            if let Some(existing) = registry.touch(target) {
                return Some(existing);
            }
            let evicted = registry.insert(target.to_path_buf(), state.clone(), estimated_bytes);
            let selected = registry.resident_state(target);
            (selected, evicted)
        };

        self.record_evictions(&evicted);
        self.sync_watcher_scope().await;

        // A snapshot larger than the whole budget is returned to the current
        // request but is not retained; the next request may retry after the
        // operator raises the budget.
        selected.or(Some(state))
    }

    fn record_evictions(&self, evicted: &[PathBuf]) {
        if evicted.is_empty() {
            return;
        }
        for path in evicted {
            tracing::info!("loctree-lsp: evicted resident workspace {}", path.display());
        }
        let released = crate::memory::release_unused_allocator_memory();
        if released > 0 {
            tracing::debug!(
                allocator_bytes_released = released,
                "released allocator pages after workspace eviction"
            );
        }
    }

    async fn sync_watcher_scope(&self) {
        let Some(root) = self.workspace_root_path().await else {
            return;
        };
        let desired = {
            let mode = self.workspace_mode.read().await;
            let registry = self.workspaces.read().await;
            workspaces::watcher_scope(&root, &mode, &registry)
        };
        if let Some(tx) = self.watcher_scope_tx.read().await.as_ref() {
            let _ = tx.send(desired);
        }
    }

    async fn is_mega_root(&self) -> bool {
        self.workspace_mode.read().await.is_mega_root()
    }

    async fn account_root_snapshot(&self, root: &Path) {
        if !self.snapshot.is_loaded().await {
            return;
        }
        let evicted = self.workspaces.write().await.set_pinned_root(
            workspaces::canonicalize(root),
            workspaces::estimated_snapshot_bytes(root),
        );
        self.record_evictions(&evicted);
        self.sync_watcher_scope().await;
    }

    async fn discover_workspace_paths(&self) -> Vec<PathBuf> {
        let Some(root) = self.workspace_root_path().await else {
            return Vec::new();
        };
        let depth = *self.workspaces_max_depth.read().await;
        tokio::task::spawn_blocking(move || workspaces::discover_loctree_dirs(&root, depth))
            .await
            .unwrap_or_default()
    }

    async fn replace_discovered_workspaces(&self, dirs: Vec<PathBuf>) {
        let removed = self.workspaces.write().await.replace_discovered(dirs);
        self.record_evictions(&removed);
        self.sync_watcher_scope().await;
    }

    async fn eager_hydrate_discovered(&self) {
        let paths = self.workspaces.read().await.discovered_paths();
        for path in paths {
            let _ = self.hydrate_workspace(&path, true).await;
        }
    }

    async fn reload_resident_workspaces(&self) {
        let residents: Vec<(PathBuf, SnapshotState)> = {
            let registry = self.workspaces.read().await;
            registry
                .resident_paths()
                .into_iter()
                .filter_map(|path| registry.resident_state(&path).map(|state| (path, state)))
                .collect()
        };

        for (path, state) in residents {
            if let Err(err) = state.load(&path).await {
                tracing::warn!(
                    "loctree-lsp: resident workspace {} reload failed: {}",
                    path.display(),
                    err
                );
                continue;
            }
            let evicted = self
                .workspaces
                .write()
                .await
                .update_estimated_bytes(&path, workspaces::estimated_snapshot_bytes(&path));
            self.record_evictions(&evicted);
        }
        self.sync_watcher_scope().await;
    }

    /// Route to the most specific known workspace containing this directory.
    async fn routed_root(&self, project: Option<&Path>) -> Result<Option<PathBuf>> {
        let root = self
            .workspace_root_path()
            .await
            .map(|root| workspaces::canonicalize(&root));
        let Some(project) = project else {
            return Ok(root);
        };
        let target = if project.is_absolute() {
            project.to_path_buf()
        } else {
            root.as_ref()
                .map_or_else(|| project.to_path_buf(), |root| root.join(project))
        };
        if let Ok(target) = target.canonicalize()
            && target.is_dir()
        {
            let registry = self.workspaces.read().await;
            if registry.contains_discovered(&target) {
                return Ok(Some(target));
            }
            if let Some(known) = target
                .ancestors()
                .skip(1)
                .find(|path| registry.contains_discovered(path))
            {
                return Ok(Some(known.to_path_buf()));
            }
            if root.as_ref().is_some_and(|root| target.starts_with(root)) {
                return Ok(root);
            }
        }
        Err(tower_lsp::jsonrpc::Error::invalid_params(format!(
            "Unknown project: {}",
            project.display()
        )))
    }

    async fn workspace_root_path(&self) -> Option<PathBuf> {
        self.workspace_root
            .read()
            .await
            .as_deref()
            .map(PathBuf::from)
    }

    /// Custom request handler for `loctree/workspaces`.
    ///
    /// Returns the root workspace plus every sub-project the daemon
    /// knows about. Each row carries `has_snapshot`, `files`,
    /// `languages`, and `snapshot_age_seconds` so agents can decide
    /// whether to ask for a refresh before issuing a routed request.
    pub async fn workspaces(&self, _params: WorkspacesParams) -> Result<WorkspacesResponse> {
        let mut rows: Vec<WorkspaceInfo> = Vec::new();

        if let Some(root) = self.workspace_root_path().await {
            rows.push(workspace_info(&self.snapshot, &root, true).await);
        }

        let discovered = self.workspaces.read().await.discovered_paths();
        let mut sub_rows: Vec<WorkspaceInfo> = Vec::with_capacity(discovered.len());
        for path in discovered {
            let state = self.workspaces.read().await.resident_state(&path);
            if let Some(state) = state {
                sub_rows.push(workspace_info(&state, &path, false).await);
            } else {
                sub_rows.push(WorkspaceInfo {
                    root: path.to_string_lossy().to_string(),
                    is_root: false,
                    has_snapshot: false,
                    files: 0,
                    languages: Vec::new(),
                    snapshot_age_seconds: workspaces::snapshot_age(&path),
                });
            }
        }
        sub_rows.sort_by(|a, b| a.root.cmp(&b.root));
        rows.extend(sub_rows);

        Ok(WorkspacesResponse { workspaces: rows })
    }

    /// Look up (or lazily create) the [`DiffSession`] for a routed
    /// workspace. Sessions live in `Backend::diff_sessions`
    /// and are keyed by canonical path so `lastQuery` continues to
    /// resolve across requests within the same daemon process.
    async fn diff_session_for(&self, key: &Path) -> Arc<RwLock<DiffSession>> {
        let canonical = workspaces::canonicalize(key);
        let mut sessions = self.diff_sessions.write().await;
        sessions
            .entry(canonical)
            .or_insert_with(|| Arc::new(RwLock::new(DiffSession::default())))
            .clone()
    }

    /// Custom request handler for `loctree/diff`.
    ///
    /// Returns session-local structural deltas for the routed
    /// workspace. `since` accepts `epoch`, `lastScan`, `lastQuery`,
    /// or returns a typed `unsupported_since` error for git revs
    /// (deferred to v2 — see [`crate::diff`] module docs).
    pub async fn diff(&self, params: DiffParams) -> Result<DiffResponse> {
        let routed = self.routed_snapshot(params.project.as_deref()).await?;
        let routed_root = self
            .routed_root(params.project.as_deref())
            .await?
            .ok_or_else(|| tower_lsp::jsonrpc::Error {
                code: tower_lsp::jsonrpc::ErrorCode::ServerError(-32001),
                message: "loctree-lsp has no workspace root yet — wait for `initialized`".into(),
                data: None,
            })?;

        let guard = routed
            .get()
            .await
            .ok_or_else(|| tower_lsp::jsonrpc::Error {
                code: tower_lsp::jsonrpc::ErrorCode::ServerError(-32001),
                message: "loctree snapshot not loaded yet — try again after `initialized`".into(),
                data: None,
            })?;
        let loaded = guard.as_ref().ok_or_else(|| tower_lsp::jsonrpc::Error {
            code: tower_lsp::jsonrpc::ErrorCode::ServerError(-32001),
            message: "loctree snapshot is empty".into(),
            data: None,
        })?;

        // Borrow the current snapshot via Arc so the session can keep
        // it for the next `lastQuery` request without holding the
        // outer guard across .await.
        let current_snapshot = Arc::new(loaded.snapshot.clone());
        drop(guard);

        let session_handle = self.diff_session_for(&routed_root).await;
        let session = session_handle.read().await;
        let baseline_arc = match params.since.as_str() {
            "epoch" => None,
            "lastScan" => session.last_scan(),
            "lastQuery" => session.last_query(),
            marker if marker.starts_with("snapshot:") => {
                match session.snapshot_for_marker(marker) {
                    Some(snapshot) => Some(snapshot),
                    None => return Ok(diff_handler::unsupported_since(marker)),
                }
            }
            other => return Ok(diff_handler::unsupported_since(other)),
        };
        drop(session);

        let snapshot_id = semantic_handler::snapshot_pagination_id(&current_snapshot);
        let chunk_size = match params.chunk_size {
            Some(value) => value,
            None => *self.default_chunk_size.read().await,
        };
        let baseline = baseline_arc.as_deref();
        let response = diff_handler::compute_paginated(
            baseline,
            &current_snapshot,
            &params.since,
            params.cursor.as_deref(),
            chunk_size,
            &snapshot_id,
        )
        .map_err(|err| {
            tower_lsp::jsonrpc::Error::invalid_params(format!(
                "loctree/diff cursor decode failed: {err}"
            ))
        })?;

        // Advance the lastQuery marker only on success — `epoch` and
        // `lastScan` callers also benefit from a fresh baseline so the
        // next `lastQuery` call is consistent with what they just saw.
        let mut session = session_handle.write().await;
        session.advance(current_snapshot);
        Ok(response)
    }

    /// Custom request handler for `loctree/semantic`.
    ///
    /// Routes to per-workspace snapshot, validates `scope`, and
    /// delegates to [`crate::semantic`] for the actual composer call.
    /// `scope = "symbol"` returns the staged
    /// `symbol_scope_unimplemented` response with a hint to use
    /// `scope = "file"` instead.
    pub async fn semantic(&self, params: SemanticParams) -> Result<SemanticResponse> {
        let routed = self.routed_snapshot(params.project.as_deref()).await?;
        let guard = routed
            .get()
            .await
            .ok_or_else(|| tower_lsp::jsonrpc::Error {
                code: tower_lsp::jsonrpc::ErrorCode::ServerError(-32001),
                message: "loctree snapshot not loaded yet — try again after `initialized`".into(),
                data: None,
            })?;
        let loaded = guard.as_ref().ok_or_else(|| tower_lsp::jsonrpc::Error {
            code: tower_lsp::jsonrpc::ErrorCode::ServerError(-32001),
            message: "loctree snapshot is empty".into(),
            data: None,
        })?;

        let snapshot_id = semantic_handler::snapshot_pagination_id(&loaded.snapshot);

        match params.scope.as_str() {
            "file" => {
                let target = params.target.clone().ok_or_else(|| {
                    tower_lsp::jsonrpc::Error::invalid_params(
                        "loctree/semantic scope=file requires a target file path",
                    )
                })?;
                let data = semantic_handler::compute_file_scope(
                    &loaded.snapshot,
                    &target,
                    params.project.clone(),
                    &params.kinds,
                );
                Ok(SemanticResponse {
                    status: "ok".to_string(),
                    hint: None,
                    scope: "file".to_string(),
                    target: Some(target),
                    data,
                    pagination: semantic_handler::singleton_pagination(),
                })
            }
            "symbol" => Ok(semantic_handler::symbol_scope_response(params.target)),
            "project" => {
                let chunk_size = match params.chunk_size {
                    Some(value) => value,
                    None => *self.default_chunk_size.read().await,
                };
                let data = semantic_handler::compute_project_scope(
                    &loaded.snapshot,
                    params.project.clone(),
                    &params.kinds,
                );
                let (paged_data, pagination) = semantic_handler::paginate_project(
                    data,
                    params.cursor.as_deref(),
                    chunk_size,
                    &snapshot_id,
                )
                .map_err(|err| {
                    tower_lsp::jsonrpc::Error::invalid_params(format!(
                        "loctree/semantic cursor decode failed: {err}"
                    ))
                })?;
                Ok(SemanticResponse {
                    status: "ok".to_string(),
                    hint: None,
                    scope: "project".to_string(),
                    target: None,
                    data: paged_data,
                    pagination,
                })
            }
            other => Err(tower_lsp::jsonrpc::Error::invalid_params(format!(
                "loctree/semantic unknown scope: `{other}` (use file|symbol|project)"
            ))),
        }
    }

    /// Custom request handler for `loctree/aicx`.
    ///
    /// Read-only AICX memory continuity for the routed workspace.
    /// Always succeeds at the LSP-error level — if AICX is missing,
    /// the response carries `status = "aicx_unavailable"` with a hint.
    pub async fn aicx(&self, params: AicxParams) -> Result<AicxResponse> {
        let routed = self.routed_snapshot(params.project.as_deref()).await?;
        let routed_root = self.routed_root(params.project.as_deref()).await?;

        let guard = routed
            .get()
            .await
            .ok_or_else(|| tower_lsp::jsonrpc::Error {
                code: tower_lsp::jsonrpc::ErrorCode::ServerError(-32001),
                message: "loctree snapshot not loaded yet — try again after `initialized`".into(),
                data: None,
            })?;
        let loaded = guard.as_ref().ok_or_else(|| tower_lsp::jsonrpc::Error {
            code: tower_lsp::jsonrpc::ErrorCode::ServerError(-32001),
            message: "loctree snapshot is empty".into(),
            data: None,
        })?;

        Ok(aicx_handler::compute(
            &loaded.snapshot,
            &params,
            routed_root.as_deref(),
        ))
    }

    /// Custom request handler for `loctree/astQuery`.
    ///
    /// Reparses snapshot files on demand through `loctree-ast`. As of
    /// this implementation, the handler
    /// also consults the per-URI [`LiveAstStore`] before falling back to
    /// disk — open JS/TS/TSX documents query their live (possibly
    /// unsaved) tree-sitter tree, while closed files keep the on-disk
    /// path. Capability JSON advertises `liveDocumentCache: true`.
    pub async fn ast_query(&self, params: AstQueryParams) -> Result<AstQueryResponse> {
        let routed = self.routed_snapshot(params.project.as_deref()).await?;
        let guard = routed
            .get()
            .await
            .ok_or_else(|| tower_lsp::jsonrpc::Error {
                code: tower_lsp::jsonrpc::ErrorCode::ServerError(-32001),
                message: "loctree snapshot not loaded yet — try again after `initialized`".into(),
                data: None,
            })?;
        let loaded = guard.as_ref().ok_or_else(|| tower_lsp::jsonrpc::Error {
            code: tower_lsp::jsonrpc::ErrorCode::ServerError(-32001),
            message: "loctree snapshot is empty".into(),
            data: None,
        })?;

        ast_query_handler::compute_with_live(
            &loaded.snapshot,
            &loaded.workspace_root,
            &params,
            Some(&self.live_ast),
        )
        .map_err(ast_query_handler::to_lsp_error)
    }

    /// Join the shared acquisition path during startup as soon as the root
    /// is known. Editor graph requests can join the same scan.
    async fn load_snapshot(&self) {
        let Some(path) = self.workspace_root_path().await else {
            return;
        };
        self.snapshot.require_query();
        let requested_at = self.snapshot.start_load();
        match run_scan(&path).await {
            Ok(completion) => {
                if completion
                    .install_committed(&self.snapshot, &self.client, &path, requested_at)
                    .await
                {
                    self.client
                        .log_message(MessageType::INFO, "loctree snapshot loaded")
                        .await;
                }
            }
            Err(error) => {
                tracing::warn!("Snapshot startup failed: {error}");
                self.client
                    .log_message(
                        MessageType::WARNING,
                        format!("loctree snapshot unavailable: {error}"),
                    )
                    .await;
            }
        }
        self.account_root_snapshot(&path).await;
    }

    /// Custom notification handler for `loctree/refresh`.
    ///
    /// Joins the save worker. It re-reads the checkout store. It does not
    /// start a source scan.
    pub async fn refresh(&self) {
        if let Some(root) = self.workspace_root_path().await {
            self.refresh.request_reload(root);
            // Store read of residents already in memory. Not a source scan.
            self.reload_resident_workspaces().await;
            self.spawn_refresh_worker().await;
        }
    }

    /// `loctree/status`: store path, generation, staleness, last refresh, queue.
    pub async fn status(&self, _params: Option<serde_json::Value>) -> Result<serde_json::Value> {
        if let Some(root) = self.workspace_root_path().await {
            self.refresh.sync_store(&root, &[], false).await;
            // The store can advance before subscription or while the OS is
            // batching events. Wake the existing watcher without scanning.
            if let Some(watcher) = self.watcher_reload.read().await.clone()
                && watcher.status_reload
                && checkout_changed(&self.snapshot, &root).await
            {
                watcher.pending.mark_reload_only(&root);
                let _ = watcher.wake.try_send(());
            }
        }
        let mut status = self.refresh.status_json();
        if self.snapshot.needs_query() {
            status["stale"] = serde_json::Value::Bool(true);
        }
        Ok(status)
    }

    async fn spawn_refresh_worker(&self) {
        let mut slot = self.refresh_task.write().await;
        if slot.is_some() {
            return;
        }
        let coordinator = self.refresh.clone();
        let snapshot = self.snapshot.clone();
        let client = self.client.clone();
        let severity = Arc::clone(&self.severity);
        let cached = Arc::clone(&self.cached_diagnostics);
        let documents = Arc::clone(&self.documents);
        let task = tokio::spawn(async move {
            refresh_loop(coordinator, snapshot, client, severity, cached, documents).await;
        });
        *slot = Some(task);
    }

    async fn resolved_blast_title(&self, file_path: &str) -> Option<(String, u64)> {
        let routed = self.root_query_snapshot().await;
        let guard = routed.get().await?;
        let loaded = guard.as_ref()?;
        Some(Self::blast_title(loaded, file_path))
    }

    fn blast_title(loaded: &crate::snapshot::LoadedSnapshot, file_path: &str) -> (String, u64) {
        let key = blast::normalize(file_path);
        if let Some(title) = loaded.blast_titles.get(&key) {
            return (title.clone(), loaded.generation);
        }
        let summary = blast::summarize(&loaded.workspace_root, &loaded.snapshot, file_path, true);
        let title = blast::format_blast(&summary);
        loaded.blast_titles.insert(key, title.clone());
        (title, loaded.generation)
    }

    /// Long-lived editor processes have been observed at 3.9 GB RSS after
    /// ~38 h: the residency budget only governs parsed snapshots, while
    /// live ASTs, symbol trackers and allocator page retention sit outside
    /// it. The sentinel measures CURRENT RSS on an interval; above the soft
    /// limit it sheds every rebuildable cache and asks the allocator to
    /// return free pages, and if RSS re-measured AFTER that relief is still
    /// above the hard limit it exits the process so the editor's standard
    /// LSP restart policy brings back a fresh server. Tunable / disableable
    /// via LOCTREE_LSP_RSS_{SOFT_MB,HARD_MB,CHECK_SECS} (0 disables a leg).
    async fn spawn_rss_sentinel(&self) {
        let config = crate::memory::RssSentinelConfig::from_env();
        if !config.enabled() || crate::memory::current_rss_bytes().is_none() {
            return;
        }
        let client = self.client.clone();
        let live_ast = self.live_ast.clone();
        let symbol_tracker = Arc::clone(&self.symbol_tracker);
        let workspaces = Arc::clone(&self.workspaces);
        let diff_sessions = Arc::clone(&self.diff_sessions);
        let task = tokio::spawn(async move {
            let mib = |bytes: u64| bytes / (1024 * 1024);
            let mut interval =
                tokio::time::interval(std::time::Duration::from_secs(config.check_interval_secs));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                interval.tick().await;
                let Some(rss) = crate::memory::current_rss_bytes() else {
                    return;
                };
                let over_soft = config.soft_limit_bytes > 0 && rss > config.soft_limit_bytes;
                let over_hard = config.hard_limit_bytes > 0 && rss > config.hard_limit_bytes;
                if !(over_soft || over_hard) {
                    continue;
                }
                live_ast.clear();
                symbol_tracker.write().await.clear();
                let evicted = workspaces.write().await.evict_all_resident();
                diff_sessions.write().await.clear();
                let released = crate::memory::release_unused_allocator_memory();
                let after = crate::memory::current_rss_bytes().unwrap_or(rss);
                let message = format!(
                    "loctree-lsp RSS sentinel: {} MiB > {} MiB soft limit — dropped live ASTs, symbol trackers, {} resident snapshot(s), diff sessions; allocator released {} MiB; RSS now {} MiB",
                    mib(rss),
                    mib(config.soft_limit_bytes),
                    evicted,
                    mib(released as u64),
                    mib(after),
                );
                tracing::warn!("{message}");
                client.log_message(MessageType::WARNING, &message).await;
                if config.hard_limit_bytes > 0 && after > config.hard_limit_bytes {
                    let farewell = format!(
                        "loctree-lsp RSS sentinel: {} MiB still above the {} MiB hard limit after relief — exiting so the editor restarts a fresh server",
                        mib(after),
                        mib(config.hard_limit_bytes),
                    );
                    tracing::error!("{farewell}");
                    client.log_message(MessageType::ERROR, &farewell).await;
                    std::process::exit(1);
                }
            }
        });
        *self.rss_sentinel_task.write().await = Some(task);
    }

    /// Start the background filesystem watcher.
    ///
    /// Subscribes to `root` recursively, debounces fs events per the
    /// configured window, and triggers an incremental rescan + snapshot
    /// reload on each batch. Emits `loctree/scanProgress` notifications
    /// at `scanning` → `done` (or `failed`).
    ///
    /// No-op when:
    /// - the watcher is disabled via `loctree.watcher.enabled = false`,
    /// - a watcher task is already running.
    async fn start_watcher(&self, root: PathBuf) {
        let config = self.watcher_config.read().await.clone();
        if !config.enabled {
            tracing::info!("loctree watcher disabled via init options");
            return;
        }
        if self.watcher_task.read().await.is_some() {
            tracing::debug!("loctree watcher already running");
            return;
        }

        let client = self.client.clone();
        let snapshot = self.snapshot.clone();
        let workspaces = self.workspaces.clone();
        // the watcher rotates each workspace's last_scan
        // baseline before the reload — the previous "current"
        // snapshot becomes the new lastScan baseline.
        let diff_sessions = self.diff_sessions.clone();
        let refresh = self.refresh.clone();
        let root_for_task = root.clone();
        let initial_scope = {
            let mode = self.workspace_mode.read().await;
            let registry = self.workspaces.read().await;
            workspaces::watcher_scope(&root, &mode, &registry)
        };
        let strict_root_watch = !self.is_mega_root().await;

        // Paths are coalesced into at most one entry per resident root. A
        // bounded wake channel cannot lose edits: saturation only means the
        // already-pending batch will consume another root's dirty bit too.
        let inputs = Arc::new(std::sync::RwLock::new(
            initial_scope
                .iter()
                .map(|root| (root.clone(), Arc::new(WatcherInputs::new(root))))
                .collect::<HashMap<_, _>>(),
        ));
        let pending = PendingRescans::default();
        let pending_for_handler = pending.clone();
        let inputs_for_handler = inputs.clone();
        let config_for_handler = config.clone();
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<()>(1);
        let event_wake = event_tx.clone();
        let event_handler = move |result: notify::Result<notify::Event>| {
            let filters = inputs_for_handler
                .read()
                .unwrap_or_else(|error| error.into_inner());
            if let Ok(event) = &result {
                tracing::trace!(
                    event_kind = ?event.kind,
                    event_paths = ?event.paths.iter().take(8).collect::<Vec<_>>(),
                    event_path_count = event.paths.len(),
                    need_rescan = event.need_rescan(),
                    event_attributes = ?event.attrs,
                    "loctree filesystem notification"
                );
            }
            let mut marked = false;
            match result {
                Ok(event) if !matches!(event.kind, notify::EventKind::Access(_)) => {
                    for (root, filter) in filters.iter() {
                        if let Some(request) = filter.event_request(&event, &config_for_handler) {
                            tracing::debug!(
                                accepted_root = %root.display(),
                                ?request,
                                "loctree filesystem notification accepted"
                            );
                            pending_for_handler.merge(root, request);
                            marked = true;
                        }
                    }
                }
                Err(error) => {
                    tracing::debug!(
                        error = %error,
                        root_count = filters.len(),
                        "loctree watcher error invalidates resident roots"
                    );
                    // An OS queue overrun cannot silently discard edits.
                    for root in filters.keys() {
                        if crate::watcher::calm_active(&config_for_handler) {
                            pending_for_handler.mark_reload_only(root);
                        } else {
                            pending_for_handler.mark(root, true);
                        }
                    }
                    marked = !filters.is_empty();
                }
                _ => {}
            }
            if marked {
                let _ = event_tx.try_send(());
            }
        };

        let mut watcher = match notify::recommended_watcher(event_handler) {
            Ok(w) => w,
            Err(err) => {
                tracing::warn!("loctree watcher init failed: {err}");
                return;
            }
        };
        let calm = crate::watcher::calm_active(&config);
        let mut active_roots = BTreeSet::new();
        let mut watched = BTreeSet::new();
        for watch_root in &initial_scope {
            let attached = crate::watcher::attach_watches(&mut watcher, watch_root, calm);
            if attached.is_empty() {
                tracing::warn!(
                    "loctree watcher attached no paths for {}",
                    watch_root.display()
                );
                if strict_root_watch && !calm {
                    return;
                }
                continue;
            }
            active_roots.insert(watch_root.clone());
            watched.extend(attached);
        }

        let status_reload = calm
            && strict_root_watch
            && active_roots.contains(&root)
            && crate::watcher::should_trigger_rescan(
                &loctree::snapshot_db::checkout_dir(&root)
                    .join(loctree::snapshot_db::SNAPSHOT_DB_FILE),
                &config,
            );
        *self.watcher_reload.write().await = Some(WatcherWake {
            pending: pending.clone(),
            wake: event_wake.clone(),
            status_reload,
        });
        // Changes made between the first load and the subscription above
        // sent no event.
        for watch_root in &active_roots {
            if calm {
                pending.mark_reload_only(watch_root);
            } else {
                pending.mark(watch_root, false);
            }
        }
        let _ = event_wake.try_send(());
        let (scope_tx, mut scope_rx) = tokio_watch::channel(initial_scope);
        *self.watcher_scope_tx.write().await = Some(scope_tx.clone());

        self.spawn_refresh_worker().await;
        let task = tokio::spawn(async move {
            // Move the watcher into the task so its lifetime tracks the
            // task. When the task ends (shutdown), the watcher drops and
            // the OS subscription is released.
            let mut watcher = watcher;
            let mut rescan_backoff = RescanBackoff::default();

            loop {
                tokio::select! {
                    changed = scope_rx.changed() => {
                        if changed.is_err() {
                            break;
                        }
                        let desired = scope_rx.borrow_and_update().clone();
                        for path in &watched {
                            if let Err(err) = watcher.unwatch(path) {
                                tracing::warn!(
                                    "loctree watcher.unwatch failed for {path:?}: {err}"
                                );
                            }
                        }
                        watched.clear();
                        active_roots.clear();
                        for watch_root in &desired {
                            let attached =
                                crate::watcher::attach_watches(&mut watcher, watch_root, calm);
                            if attached.is_empty() {
                                continue;
                            }
                            active_roots.insert(watch_root.clone());
                            watched.extend(attached);
                        }
                        let updated: HashMap<_, _> = active_roots
                            .iter()
                            .map(|root| (root.clone(), Arc::new(WatcherInputs::new(root))))
                            .collect();
                        *inputs.write().unwrap_or_else(|error| error.into_inner()) = updated;
                    }
                    first = event_rx.recv() => {
                        let Some(()) = first else {
                            break;
                        };
                        // Collect everything that arrives within the debounce
                        // window; treat them as a single batch.
                        let deadline = tokio::time::Instant::now() + config.debounce;
                        while let Ok(Some(())) =
                            tokio::time::timeout_at(deadline, event_rx.recv()).await
                        {}
                        let affected = pending.take();
                        if affected.is_empty() {
                            continue;
                        }

                        if calm && affected.values().any(|request| request.fresh) {
                            crate::watcher::retarget_controls(&mut watcher, &active_roots, &mut watched);
                        }

                        let now = Instant::now();
                        if let Some(progress) = rescan_backoff.deferred_progress(now) {
                            tracing::warn!(
                                reason = progress.reason.as_deref().unwrap_or("other"),
                                "loctree-lsp: workspace rescan deferred (backoff)"
                            );
                            client
                                .send_notification::<LoctreeScanProgress>(progress)
                                .await;
                            // Keep this batch while new edits coalesce in the
                            // pending roots; neither scans nor backoff drop them.
                            if let Some(remaining) = rescan_backoff.remaining(now) {
                                tokio::time::sleep(remaining).await;
                            }
                        }

                        let mut started = false;
                        let mut combined = ScanStats {
                            files_processed: 0,
                            total_files: 0,
                        };
                        let mut successes = 0usize;
                        let mut last_error = None;
                        let mut last_reason = RescanFailureReason::Other;
                        let mut scope_changed = false;

                        for (scan_root, request) in affected {
                            if !active_roots.contains(&scan_root) { continue; }
                            let state = if scan_root == root_for_task {
                                Some(snapshot.clone())
                            } else {
                                workspaces.read().await.resident_state(&scan_root)
                            };
                            let Some(state) = state else {
                                continue;
                            };

                            if request.reload_only && !request.fresh
                                && !checkout_changed(&state, &scan_root).await
                            {
                                continue;
                            }
                            if !started {
                                started = true;
                                client.send_notification::<LoctreeScanProgress>(
                                    ScanProgress::phase_only(ScanPhase::Scanning),
                                ).await;
                            }

                            if request.reload_only && !request.fresh {
                                if let Err(err) = state.load(&scan_root).await {
                                    state.require_query();
                                    tracing::warn!(
                                        "loctree-lsp: checkout reload failed for {}: {err}",
                                        scan_root.display()
                                    );
                                    last_error = Some(err.to_string());
                                    last_reason = prefer_enospc(
                                        last_reason,
                                        RescanFailureReason::from_error(&err),
                                    );
                                    pending.mark_reload_only(&scan_root);
                                    let _ = event_wake.try_send(());
                                } else {
                                    if scan_root == root_for_task && !state.needs_query() {
                                        refresh.request_reload(scan_root.clone());
                                    }
                                    successes = successes.saturating_add(1);
                                }
                                continue;
                            }

                            let previous = if request.fresh {
                                state.get().await
                                    .and_then(|loaded| loaded.as_ref()?.snapshot.committed_revision().cloned())
                            } else {
                                None
                            };
                            state.require_query();
                            let requested_at = state.start_load();
                            let completion = match run_scan_for_event(&scan_root, request.fresh, previous).await {
                                Ok(completion) => {
                                    combined.files_processed = combined
                                        .files_processed
                                        .saturating_add(completion.stats.files_processed);
                                    combined.total_files =
                                        combined.total_files.saturating_add(completion.stats.total_files);
                                    completion
                                }
                                Err(err) => {
                                    tracing::warn!(
                                        "loctree-lsp: workspace rescan failed for {}: {err}",
                                        scan_root.display()
                                    );
                                    last_error = Some(err.to_string());
                                    last_reason = prefer_enospc(
                                        last_reason,
                                        RescanFailureReason::from_error(err.as_ref()),
                                    );
                                    pending.mark(&scan_root, true);
                                    let _ = event_wake.try_send(());
                                    continue;
                                }
                            };

                            if completion.snapshot.scan_warning().is_none() {
                                rotate_last_scan(&state, &diff_sessions, &scan_root).await;
                            }
                            if !completion.install_committed(&state, &client, &scan_root, requested_at).await {
                                successes = successes.saturating_add(1);
                                continue;
                            }
                            if scan_root == root_for_task && !state.needs_query() {
                                refresh.request_reload(scan_root.clone());
                            }
                            inputs.write().unwrap_or_else(|error| error.into_inner()).insert(scan_root.clone(), Arc::new(WatcherInputs::new(&scan_root)));
                            successes = successes.saturating_add(1);

                            if scan_root != root_for_task {
                                let evicted = workspaces.write().await.update_estimated_bytes(
                                    &scan_root,
                                    workspaces::estimated_snapshot_bytes(&scan_root),
                                );
                                if !evicted.is_empty() {
                                    scope_changed = true;
                                    for path in evicted {
                                        tracing::info!(
                                            "loctree-lsp: evicted resident workspace {}",
                                            path.display()
                                        );
                                    }
                                }
                            }
                        }

                        if scope_changed {
                            let desired: BTreeSet<PathBuf> = workspaces
                                .read()
                                .await
                                .resident_paths()
                                .into_iter()
                                .collect();
                            let _ = scope_tx.send(desired);
                            let _ = crate::memory::release_unused_allocator_memory();
                        }

                        if !started {
                            continue;
                        }
                        if successes == 0 {
                            let delay =
                                rescan_backoff.record_failure(Instant::now(), last_reason);
                            tracing::warn!(
                                reason = last_reason.as_str(),
                                attempts = rescan_backoff.consecutive_failures(),
                                backoff_ms = delay.as_millis() as u64,
                                "loctree-lsp: workspace rescan failed; backing off"
                            );
                            client
                                .send_notification::<LoctreeScanProgress>(
                                    rescan_backoff.failure_progress(
                                        last_error.unwrap_or_else(|| {
                                            "no resident workspace remained for this event".into()
                                        }),
                                    ),
                                )
                                .await;
                            continue;
                        }
                        rescan_backoff.reset();
                        client
                            .send_notification::<LoctreeScanProgress>(ScanProgress::with_counts(
                                ScanPhase::Composing,
                                combined,
                            ))
                            .await;
                        client
                            .send_notification::<LoctreeScanProgress>(ScanProgress::with_counts(
                                ScanPhase::Done,
                                combined,
                            ))
                            .await;
                    }
                }
            }
        });

        *self.watcher_task.write().await = Some(task);
    }

    /// Custom request handler for `loctree/contextAtlas`.
    ///
    /// Returns pointers to compatible Context Atlas cards in the checkout
    /// cache. Card text is available through `loctree/contextPack`.
    /// When the atlas is missing, the response carries `status: "missing"`
    /// and a command to regenerate it.
    pub async fn context_atlas(&self, params: ContextAtlasParams) -> Result<ContextAtlasResponse> {
        // route via `params.project` when present.
        let routed = self.routed_root(params.project.as_deref()).await?;
        let workspace_root = routed.ok_or_else(|| tower_lsp::jsonrpc::Error {
            code: tower_lsp::jsonrpc::ErrorCode::ServerError(-32001),
            message: "loctree-lsp has no workspace root yet — wait for `initialized`".into(),
            data: None,
        })?;
        Ok(context_atlas::compute(&workspace_root, &params))
    }

    /// Custom request handler for `loctree/contextPack`.
    ///
    /// Streams materialized Context Atlas cards one section at a time with the
    /// same cursor/card semantics as MCP HTTP `/context_pack`, but reuses the
    /// already-loaded routed LSP snapshot instead of shelling out or scanning.
    pub async fn context_pack(&self, params: ContextPackParams) -> Result<ContextPackResponse> {
        let routed = self.routed_snapshot(params.project.as_deref()).await?;
        let routed_root = self
            .routed_root(params.project.as_deref())
            .await?
            .ok_or_else(|| tower_lsp::jsonrpc::Error {
                code: tower_lsp::jsonrpc::ErrorCode::ServerError(-32001),
                message: "loctree-lsp has no workspace root yet — wait for `initialized`".into(),
                data: None,
            })?;
        let guard = routed
            .get()
            .await
            .ok_or_else(|| tower_lsp::jsonrpc::Error {
                code: tower_lsp::jsonrpc::ErrorCode::ServerError(-32001),
                message: "loctree snapshot not loaded yet — try again after `initialized`".into(),
                data: None,
            })?;
        let loaded = guard.as_ref().ok_or_else(|| tower_lsp::jsonrpc::Error {
            code: tower_lsp::jsonrpc::ErrorCode::ServerError(-32001),
            message: "loctree snapshot is empty".into(),
            data: None,
        })?;

        context_pack::compute(&routed_root, &loaded.snapshot, &params).map_err(|err| {
            let code = match err {
                context_pack::ContextPackError::BadRequest(_) => {
                    tower_lsp::jsonrpc::ErrorCode::InvalidParams
                }
                context_pack::ContextPackError::NotFound(_) => {
                    tower_lsp::jsonrpc::ErrorCode::ServerError(-32004)
                }
                context_pack::ContextPackError::Gone(_) => {
                    tower_lsp::jsonrpc::ErrorCode::ServerError(-32010)
                }
                context_pack::ContextPackError::Internal(_) => {
                    tower_lsp::jsonrpc::ErrorCode::InternalError
                }
            };
            let mut lsp_error = tower_lsp::jsonrpc::Error {
                code,
                message: err.message().to_string().into(),
                data: None,
            };
            lsp_error.data = Some(serde_json::json!({
                "method": "loctree/contextPack",
                "kind": err.kind(),
            }));
            lsp_error
        })
    }

    /// Custom request handler for `loctree/health`.
    ///
    /// Repo-readiness gate. Returns 0-100 score, status (green/yellow/red),
    /// cycle/dead-export/twin/hotspot counts, snapshot freshness, and
    /// recommended actions. Daemon-mode agents can refuse destructive edits
    /// when score < 50 or breaking cycles exist.
    ///
    /// Errors:
    /// - `ServerError(-32001)` when no snapshot has loaded yet.
    pub async fn health(&self, params: HealthParams) -> Result<HealthResponse> {
        // route to per-workspace snapshot when `project` is set.
        let routed = self.routed_snapshot(params.project.as_deref()).await?;
        let guard = routed
            .get()
            .await
            .ok_or_else(|| tower_lsp::jsonrpc::Error {
                code: tower_lsp::jsonrpc::ErrorCode::ServerError(-32001),
                message: "loctree snapshot not loaded yet — try again after `initialized`".into(),
                data: None,
            })?;
        let loaded = guard.as_ref().ok_or_else(|| tower_lsp::jsonrpc::Error {
            code: tower_lsp::jsonrpc::ErrorCode::ServerError(-32001),
            message: "loctree snapshot is empty".into(),
            data: None,
        })?;

        let stale = is_snapshot_stale(&loaded.snapshot, &loaded.workspace_root);
        Ok(health::compute_health(
            &loaded.snapshot,
            &loaded.workspace_root,
            stale,
            &params,
        ))
    }

    /// Custom request handler for `loctree/follow`.
    ///
    /// Consolidates the analyzer's structural-signal surface (cycles,
    /// dead exports, twins, hotspots, ...) under one verb. Mirrors
    /// `loct follow <scope>` from the CLI.
    ///
    /// Errors:
    /// - `ServerError(-32001)` when no snapshot has loaded yet.
    pub async fn follow(&self, params: FollowParams) -> Result<FollowResponse> {
        let routed = self.routed_snapshot(params.project.as_deref()).await?;
        let guard = routed
            .get()
            .await
            .ok_or_else(|| tower_lsp::jsonrpc::Error {
                code: tower_lsp::jsonrpc::ErrorCode::ServerError(-32001),
                message: "loctree snapshot not loaded yet — try again after `initialized`".into(),
                data: None,
            })?;
        let loaded = guard.as_ref().ok_or_else(|| tower_lsp::jsonrpc::Error {
            code: tower_lsp::jsonrpc::ErrorCode::ServerError(-32001),
            message: "loctree snapshot is empty".into(),
            data: None,
        })?;

        let snapshot_id = semantic_handler::snapshot_pagination_id(&loaded.snapshot);
        let chunk_size = match params.chunk_size {
            Some(value) => value,
            None => *self.default_chunk_size.read().await,
        };
        let mut params = params;
        params.chunk_size = Some(chunk_size);

        follow::compute_paginated(
            &loaded.snapshot,
            &loaded.workspace_root,
            &params,
            &snapshot_id,
        )
        .map_err(|err| {
            tower_lsp::jsonrpc::Error::invalid_params(format!(
                "loctree/follow cursor decode failed: {err}"
            ))
        })
    }

    /// Custom request handler for `loctree/body`.
    ///
    /// Returns the bounded source body for `symbol` using
    /// [`loctree::body::query_symbol_body`] — the same engine the `loct body`
    /// CLI uses, so the response is byte-for-byte the `loct body --json` shape
    /// (`{ symbol, bodies: [...] }`). An optional `file` filter disambiguates
    /// symbols defined in more than one file.
    ///
    /// Errors:
    /// - `ServerError(-32001)` when no snapshot has loaded yet.
    pub async fn body(&self, params: BodyParams) -> Result<BodyResponse> {
        let routed = self.routed_snapshot(params.project.as_deref()).await?;
        let guard = routed
            .get()
            .await
            .ok_or_else(|| tower_lsp::jsonrpc::Error {
                code: tower_lsp::jsonrpc::ErrorCode::ServerError(-32001),
                message: "loctree snapshot not loaded yet — try again after `initialized`".into(),
                data: None,
            })?;
        let loaded = guard.as_ref().ok_or_else(|| tower_lsp::jsonrpc::Error {
            code: tower_lsp::jsonrpc::ErrorCode::ServerError(-32001),
            message: "loctree snapshot is empty".into(),
            data: None,
        })?;

        let result =
            loctree::body::query_symbol_body(&loaded.snapshot, &params.symbol, params.max_lines);
        let mut response = BodyResponse::from_result(result, params.file.as_deref());
        loctree::body::apply_read_limits(&mut response.bodies, params.max_chars, params.no_limit)
            .map_err(|error| tower_lsp::jsonrpc::Error {
            code: tower_lsp::jsonrpc::ErrorCode::ServerError(-32002),
            message: error.to_string().into(),
            data: serde_json::to_value(&error).ok(),
        })?;
        Ok(response)
    }

    /// Custom request handler for `loctree/find`.
    ///
    /// Semantic-aware symbol search. Delegates to
    /// `loctree::analyzer::search::run_search` and applies LSP-side filters
    /// (mode / lang / dead_only / exported_only / limit).
    ///
    /// Errors:
    /// - `ServerError(-32001)` when no snapshot has loaded yet.
    pub async fn find(&self, params: FindParams) -> Result<FindResponse> {
        let routed = self.routed_snapshot(params.project.as_deref()).await?;
        let guard = routed
            .get()
            .await
            .ok_or_else(|| tower_lsp::jsonrpc::Error {
                code: tower_lsp::jsonrpc::ErrorCode::ServerError(-32001),
                message: "loctree snapshot not loaded yet — try again after `initialized`".into(),
                data: None,
            })?;
        let loaded = guard.as_ref().ok_or_else(|| tower_lsp::jsonrpc::Error {
            code: tower_lsp::jsonrpc::ErrorCode::ServerError(-32001),
            message: "loctree snapshot is empty".into(),
            data: None,
        })?;

        // Mode: literal — the exact-identifier truth layer. Intercept BEFORE
        // run_search so the fuzzy/AST engine never touches the literal answer.
        // Reuses the shared occurrences scanner via `find::scan_literal`, so the
        // file/line set is identical to `loct occurrences` and the MCP
        // `find(mode=literal)` for the same snapshot.
        if params.mode.eq_ignore_ascii_case("literal") {
            let base = self.routed_root(params.project.as_deref()).await?;
            let literal = self.literal_cache.get_or_scan(
                &loaded.snapshot,
                base.as_deref(),
                &params.query,
                loctree::analyzer::occurrences::ScanOptions {
                    whole_token: params.whole_token,
                    no_generated: false,
                },
                loctree::analyzer::occurrences::FileScope {
                    file: params.file.as_deref(),
                },
            );
            // Multi-literal pipe-OR: fuzzy hints per simple segment (never evidence).
            let patterns = loctree::analyzer::occurrences::expand_literal_patterns(
                std::slice::from_ref(&params.query),
            );
            let fuzzy = if patterns.len() > 1 {
                let mut all = Vec::new();
                for pattern in &patterns {
                    all.extend(loctree::analyzer::search::literal_fuzzy_suggestions(
                        pattern,
                        &loaded.snapshot.files,
                    ));
                }
                all
            } else {
                loctree::analyzer::search::literal_fuzzy_suggestions(
                    params.query.trim(),
                    &loaded.snapshot.files,
                )
            };
            return Ok(find::build_literal_response(literal, fuzzy, &params));
        }

        let query = find::build_query(&params);
        let results = loctree::analyzer::search::run_search(
            &query,
            &loaded.snapshot.files,
            loaded
                .snapshot
                .metadata
                .roots
                .first()
                .map(std::path::Path::new),
        );
        let snapshot_id = semantic_handler::snapshot_pagination_id(&loaded.snapshot);
        let chunk_size = match params.chunk_size {
            Some(value) => value,
            None => *self.default_chunk_size.read().await,
        };
        let mut params = params;
        params.chunk_size = Some(chunk_size);

        find::build_response_paginated(results, &params, &snapshot_id).map_err(|err| {
            tower_lsp::jsonrpc::Error::invalid_params(format!(
                "loctree/find cursor decode failed: {err}"
            ))
        })
    }

    /// Custom request handler for `loctree/impact`.
    ///
    /// Returns blast-radius analysis (direct + optional transitive consumers)
    /// for a target file using `loctree::impact::analyze_impact`. Severity is
    /// classified per plan heuristic; dynamic-import edges are flagged as
    /// warnings.
    ///
    /// Errors:
    /// - `ServerError(-32001)` when no snapshot has loaded yet.
    pub async fn impact(&self, params: ImpactParams) -> Result<ImpactResponse> {
        let routed = self.routed_snapshot(params.project.as_deref()).await?;
        let guard = routed
            .get()
            .await
            .ok_or_else(|| tower_lsp::jsonrpc::Error {
                code: tower_lsp::jsonrpc::ErrorCode::ServerError(-32001),
                message: "loctree snapshot not loaded yet — try again after `initialized`".into(),
                data: None,
            })?;
        let loaded = guard.as_ref().ok_or_else(|| tower_lsp::jsonrpc::Error {
            code: tower_lsp::jsonrpc::ErrorCode::ServerError(-32001),
            message: "loctree snapshot is empty".into(),
            data: None,
        })?;

        let target = impact::target_string(&params);
        let opts = impact::options_from_params(&params);
        let result = loctree::impact::analyze_impact(&loaded.snapshot, &target, &opts);

        Ok(ImpactResponse::from_impact(&result, params.transitive))
    }

    /// Custom request handler for `loctree/slice`.
    ///
    /// Returns a holographic slice (core + deps + optional consumers) for the
    /// target file using `loctree::slicer::HolographicSlice`. Paths-only by
    /// contract — agents fetch file content separately.
    ///
    /// Errors:
    /// - `ServerError(-32001)` when no snapshot has loaded yet.
    /// - `InvalidParams` when the target file is not present in the current snapshot.
    pub async fn slice(&self, params: SliceParams) -> Result<SliceResponse> {
        let routed = self.routed_snapshot(params.project.as_deref()).await?;
        let guard = routed
            .get()
            .await
            .ok_or_else(|| tower_lsp::jsonrpc::Error {
                code: tower_lsp::jsonrpc::ErrorCode::ServerError(-32001),
                message: "loctree snapshot not loaded yet — try again after `initialized`".into(),
                data: None,
            })?;
        let loaded = guard.as_ref().ok_or_else(|| tower_lsp::jsonrpc::Error {
            code: tower_lsp::jsonrpc::ErrorCode::ServerError(-32001),
            message: "loctree snapshot is empty".into(),
            data: None,
        })?;

        let target = slice::target_string(&params);
        let cfg = slice::config_from_params(&params);

        let holographic =
            loctree::slicer::HolographicSlice::from_path(&loaded.snapshot, &target, &cfg)
                .ok_or_else(|| {
                    let mut err = tower_lsp::jsonrpc::Error::invalid_params(format!(
                        "target not present in snapshot: {target}"
                    ));
                    err.data = Some(serde_json::json!({ "target": target }));
                    err
                })?;

        let snapshot_id = semantic_handler::snapshot_pagination_id(&loaded.snapshot);
        let chunk_size = match params.chunk_size {
            Some(value) => value,
            None => *self.default_chunk_size.read().await,
        };

        let identity = ResponseIdentity::from_snapshot(
            params.project.as_deref(),
            &loaded.workspace_root,
            &loaded.snapshot,
            snapshot_id.clone(),
        );

        SliceResponse::from_holographic_paginated(
            &holographic,
            params.cursor.as_deref(),
            chunk_size,
            &snapshot_id,
        )
        .map(|response| response.with_identity(identity))
        .map_err(|err| {
            tower_lsp::jsonrpc::Error::invalid_params(format!(
                "loctree/slice cursor decode failed: {err}"
            ))
        })
    }

    /// Custom request handler for `loctree/symbolContext` — the keystone
    /// of the Context-King surface.
    ///
    /// Returns one bounded literal context pack for the symbol at
    /// `file + position`: export/internal status (resolved from the symbol
    /// IDENTITY via the snapshot lookup `hover.rs` uses — NOT from `find`
    /// literal's `dead_status` stub), the bounded body (reusing
    /// [`loctree::body::query_symbol_body`] with `file` disambiguation),
    /// paginated literal occurrences (reusing the shared occurrences
    /// scanner), and best-effort `parent_context` from the live tree.
    ///
    /// Errors:
    /// - `ServerError(-32001)` when no snapshot has loaded yet.
    pub async fn symbol_context(
        &self,
        params: SymbolContextParams,
    ) -> Result<SymbolContextResponse> {
        let routed = self.routed_snapshot(params.project.as_deref()).await?;
        let guard = routed
            .get()
            .await
            .ok_or_else(|| tower_lsp::jsonrpc::Error {
                code: tower_lsp::jsonrpc::ErrorCode::ServerError(-32001),
                message: "loctree snapshot not loaded yet — try again after `initialized`".into(),
                data: None,
            })?;
        let loaded = guard.as_ref().ok_or_else(|| tower_lsp::jsonrpc::Error {
            code: tower_lsp::jsonrpc::ErrorCode::ServerError(-32001),
            message: "loctree snapshot is empty".into(),
            data: None,
        })?;

        let position: Position = params.position.into();

        // 1. Symbol IDENTITY → export/internal. Reuses the same snapshot
        //    file/line lookup the hover provider uses; falls back to the
        //    `symbol` hint when no declaration sits on the cursor line.
        let identity = symbol_context::resolve_identity(
            &loaded.snapshot,
            &params.file,
            position,
            params.symbol.as_deref(),
        );

        // Resolved name: identity wins, else the caller's hint, else empty.
        let symbol_name = identity
            .as_ref()
            .map(|id| id.name.clone())
            .or_else(|| params.symbol.clone())
            .unwrap_or_default();

        let (exported, internal, range, kind, defined_in) = match &identity {
            Some(id) => (
                Some(id.exported),
                Some(id.internal),
                symbol_context::line_range(id.line),
                id.kind.clone(),
                id.defined_in.clone(),
            ),
            None => (None, None, None, None, None),
        };

        // 2. Body — disambiguated to the file that actually DECLARES the symbol.
        //    For a local symbol that is `params.file`; for a symbol resolved
        //    cross-file through the import graph it is the declaring file
        //    `defined_in`, so an imported symbol shows its real body instead of
        //    body_error="not_found_in_file". We still never scan-and-guess a
        //    body from an unrelated same-named file (the showBody trap).
        let body_file = defined_in.as_deref().unwrap_or(params.file.as_str());
        let body_resolution = if symbol_name.is_empty() {
            symbol_context::BodyResolution {
                body: None,
                error: None,
            }
        } else {
            symbol_context::build_body(
                &loaded.snapshot,
                &symbol_name,
                body_file,
                params.body_max_lines_resolved(),
            )
        };

        // 3. Occurrences — literal scan, reusing the shared scanner the same
        //    way `loctree/find` mode=literal does.
        let occurrences = if symbol_name.is_empty() {
            symbol_context::OccurrencesContext {
                total: 0,
                same_file_total: 0,
                returned: Vec::new(),
                has_more: false,
                next_offset: None,
            }
        } else {
            let base = self.routed_root(params.project.as_deref()).await?;
            let literal = self.literal_cache.get_or_scan(
                &loaded.snapshot,
                base.as_deref(),
                &symbol_name,
                symbol_context::scan_options(&params),
                loctree::analyzer::occurrences::FileScope::default(),
            );
            symbol_context::build_occurrences(
                &literal,
                &params.file,
                params.same_file_only,
                params.offset,
                params.occurrence_limit_resolved(),
            )
        };

        // 4. Parent context — best-effort from the live tree, never fatal.
        let parent_context = match self.routed_root(params.project.as_deref()).await? {
            Some(root) => Some(symbol_context::build_parent_context(
                &self.live_ast,
                &root,
                &params.file,
                position,
            )),
            None => Some(symbol_context::ParentContext::unavailable()),
        };

        Ok(SymbolContextResponse {
            symbol: symbol_name,
            file: params.file,
            range,
            kind,
            exported,
            internal,
            defined_in,
            body: body_resolution.body,
            body_error: body_resolution.error.map(|s| s.to_string()),
            occurrences,
            parent_context,
        })
    }

    /// parse `content` through [`LiveAstStore`] and emit
    /// the `loctree/documentChanged` notification when the parse
    /// produced a tree. Also run the symbol-set diff and
    /// emits `loctree/symbolChanged` when the parse changed the
    /// top-level function / class set.
    ///
    /// Silent no-op for unsupported file extensions — the store
    /// doesn't accept them, so the daemon stays quiet rather than
    /// emitting a notification it cannot back with real AST data.
    async fn update_live_ast(&self, uri: &Url, version: i32, content: &str) {
        if let Some(payload) = self.live_ast.update(uri, version, content) {
            self.client
                .send_notification::<LoctreeDocumentChanged>(payload.clone())
                .await;
            self.emit_symbol_changes(uri, payload.version).await;
        }
    }

    /// feed INCREMENTAL `TextDocumentContentChangeEvent`s
    /// through [`LiveAstStore::apply_change`], emit
    /// `loctree/documentChanged`, and keep [`Self::documents`] in sync
    /// with the post-edit content so existing handlers (goto_def,
    /// references) still see what the editor is showing.
    /// also runs the symbol-set diff after the parse and emits
    /// `loctree/symbolChanged` when the top-level function / class set
    /// changed.
    async fn apply_live_ast_changes(
        &self,
        uri: &Url,
        version: i32,
        events: &[tower_lsp::lsp_types::TextDocumentContentChangeEvent],
    ) {
        if let Some(payload) = self.live_ast.apply_change(uri, version, events) {
            // Mirror the post-edit content into the legacy `documents`
            // cache so non-AST handlers stay coherent. The live store
            // is the source of truth for the buffer; this is a
            // bookkeeping echo.
            if let Some(doc) = self.live_ast.get(uri) {
                self.documents.insert(uri.clone(), doc.content.clone());
            }
            let payload_version = payload.version;
            self.client
                .send_notification::<LoctreeDocumentChanged>(payload)
                .await;
            self.emit_symbol_changes(uri, payload_version).await;
        } else {
            // Unsupported language or no live tree was produced — fall
            // back to the legacy "treat last event text as full doc"
            // behavior so non-AST handlers still see the latest buffer.
            if let Some(last) = events.last() {
                self.documents.insert(uri.clone(), last.text.clone());
            }
        }
    }

    /// extract symbols from the live tree for `uri`, diff
    /// against the cached metadata in [`Self::symbol_tracker`], and
    /// emit `loctree/symbolChanged` when the diff is non-empty.
    ///
    /// Resolves the workspace-relative path for the URI so the
    /// `SymbolIdV1` keys stay stable across edits; if the URI escapes
    /// the workspace root the file basename is used as a fallback.
    async fn emit_symbol_changes(&self, uri: &Url, version: i32) {
        let Some(doc) = self.live_ast.get(uri) else {
            return;
        };

        // Resolve workspace-relative path with a stable fallback.
        let file_path = if let Some(root) = self.workspace_root_path().await {
            crate::live_ast::LiveDocument::workspace_relative(uri, &root).unwrap_or_else(|| {
                uri.to_file_path()
                    .ok()
                    .and_then(|p| p.file_name().map(|f| f.to_string_lossy().into_owned()))
                    .unwrap_or_else(|| uri.path().trim_start_matches('/').to_string())
            })
        } else {
            uri.to_file_path()
                .ok()
                .and_then(|p| p.file_name().map(|f| f.to_string_lossy().into_owned()))
                .unwrap_or_else(|| uri.path().trim_start_matches('/').to_string())
        };

        let symbols = live_ast::extract_live_symbols(&doc.tree);
        let current_map = live_ast::build_symbol_map(&file_path, &symbols);

        let prev = {
            let tracker = self.symbol_tracker.read().await;
            tracker.get(uri).cloned()
        };

        let (changes, next_metadata) =
            live_ast::diff_symbol_sets(&file_path, prev.as_ref(), &current_map);

        // Always commit the new metadata so the next edit diffs against
        // a fresh baseline — even if no changes fired this pass.
        {
            let mut tracker = self.symbol_tracker.write().await;
            tracker.insert(uri.clone(), next_metadata);
        }

        if changes.is_empty() {
            return;
        }
        self.client
            .send_notification::<LoctreeSymbolChanged>(crate::live_ast::SymbolChanged {
                uri: uri.clone(),
                version,
                changes,
            })
            .await;
    }

    /// Trigger diagnostics for a document
    async fn publish_diagnostics(&self, uri: Url) {
        // Extract file path from URI
        let file_path = uri.path();
        tracing::debug!("Analyzing: {}", file_path);

        let policy = self.severity.read().await.clone();
        let routed = self.root_query_snapshot().await;
        let diags = diagnostics::collect_diagnostics(&routed, file_path, &policy).await;

        // Cache and publish
        self.cached_diagnostics.insert(uri.clone(), diags.clone());
        self.client.publish_diagnostics(uri, diags, None).await;
    }

    /// Get the workspace root path
    pub async fn workspace_root(&self) -> Option<String> {
        self.workspace_root.read().await.clone()
    }

    /// File header or a top-level export line. Other positions stay quiet
    /// so this hover does not compete with the language server.
    fn blast_hover_position(
        loaded: &crate::snapshot::LoadedSnapshot,
        file_path: &str,
        position: Position,
    ) -> bool {
        let Some(file) = loaded
            .snapshot
            .files
            .iter()
            .find(|file| blast::paths_match(&file.path, file_path))
        else {
            return false;
        };
        if position.line == 0 {
            return true;
        }
        file.exports.iter().any(|export| {
            export
                .line
                .is_some_and(|line| line.saturating_sub(1) as u32 == position.line)
        })
    }
}

async fn refresh_loop(
    coordinator: crate::refresh::RefreshCoordinator,
    snapshot: SnapshotState,
    client: Client,
    severity: Arc<RwLock<crate::diagnostics::SeverityPolicy>>,
    cached: Arc<DashMap<Url, Vec<Diagnostic>>>,
    documents: Arc<DashMap<Url, String>>,
) {
    loop {
        match coordinator.poll(std::time::Instant::now()) {
            crate::refresh::RefreshPoll::Idle => coordinator.notified().await,
            crate::refresh::RefreshPoll::Wait(delay) => {
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {}
                    _ = coordinator.notified() => {}
                }
            }
            crate::refresh::RefreshPoll::Ready(batch) => {
                let started = std::time::Instant::now();
                let applied = apply_refresh_batch(
                    &coordinator,
                    &snapshot,
                    &client,
                    &severity,
                    &cached,
                    &documents,
                    batch,
                )
                .await;
                coordinator.finish(started.elapsed(), &applied);
            }
        }
    }
}

async fn apply_refresh_batch(
    coordinator: &crate::refresh::RefreshCoordinator,
    snapshot: &SnapshotState,
    client: &Client,
    severity: &Arc<RwLock<crate::diagnostics::SeverityPolicy>>,
    cached: &DashMap<Url, Vec<Diagnostic>>,
    documents: &DashMap<Url, String>,
    batch: crate::refresh::RefreshBatch,
) -> Vec<(PathBuf, String)> {
    let root = batch
        .root
        .clone()
        .or_else(|| batch.files.first().map(|file| file.root.clone()));
    let Some(root) = root else {
        return Vec::new();
    };
    let mut applied = Vec::new();
    let mut uris = Vec::new();
    for file in batch.files {
        applied.push((file.path, file.digest));
        uris.push(file.uri);
    }
    coordinator.sync_store(&root, &applied, batch.reload).await;
    if batch.reload {
        if let Err(err) = snapshot.load(&root).await {
            snapshot.require_query();
            tracing::warn!("loctree-lsp: save-path reload failed: {err}");
        } else {
            uris.extend(documents.iter().map(|entry| entry.key().clone()));
        }
    }
    let policy = severity.read().await.clone();
    let mut seen = BTreeSet::new();
    for uri in uris {
        if !seen.insert(uri.clone()) {
            continue;
        }
        let file_path = uri.path().to_string();
        // The next completed reload will refresh open documents.
        let Some(diags) = diagnostics::current_diagnostics(snapshot, &file_path, &policy).await
        else {
            continue;
        };
        // A queued save can outlive did_close. Keep removal ordered with
        // the cache write, but never hold a DashMap guard across an await.
        {
            let Some(_open) = documents.get(&uri) else {
                continue;
            };
            cached.insert(uri.clone(), diags.clone());
        }
        client.publish_diagnostics(uri, diags, None).await;
    }
    applied
}

#[tower_lsp::async_trait]
impl LanguageServer for Backend {
    async fn initialize(&self, params: InitializeParams) -> Result<InitializeResult> {
        // Store workspace root — unless a `--root` pin already established
        // one. The pin is a deliberate fixed root (`loct watch --lsp`), so
        // a client's `rootUri` must not silently relocate the workspace.
        if let Some(root) = params.root_uri {
            let mut wr = self.workspace_root.write().await;
            if let Some(pinned) = wr.as_deref() {
                tracing::info!(
                    "Ignoring initialize rootUri {} — workspace root already pinned to {}",
                    root.path(),
                    pinned
                );
            } else {
                *wr = Some(root.path().to_string());
                tracing::info!("Workspace root: {}", root.path());
            }
        }

        // read watcher config from initializationOptions.
        let watcher_cfg = config_from_options(params.initialization_options.as_ref());
        tracing::debug!(
            "watcher config: enabled={} debounce_ms={}",
            watcher_cfg.enabled,
            watcher_cfg.debounce.as_millis()
        );
        *self.watcher_config.write().await = watcher_cfg;
        *self.severity.write().await =
            diagnostics::policy_from_options(params.initialization_options.as_ref());

        // read multi-workspace discovery depth.
        let depth = max_depth_from_options(params.initialization_options.as_ref());
        *self.workspaces_max_depth.write().await = depth;
        tracing::debug!("workspaces config: max_depth={}", depth);

        let residency =
            workspaces::residency_config_from_options(params.initialization_options.as_ref());
        let evicted = self.workspaces.write().await.set_config(residency);
        self.record_evictions(&evicted);
        tracing::debug!(
            "workspaces residency: max={} memory_budget_bytes={}",
            residency.max_resident_workspaces,
            residency.memory_budget_bytes
        );

        // read default chunk size for paginated handlers.
        let chunk = chunk_size_from_options(params.initialization_options.as_ref());
        *self.default_chunk_size.write().await = chunk;
        tracing::debug!("protocol config: default_chunk_size={}", chunk);

        // Code lenses are opt-in (off by default) to avoid cluttering the
        // gutter alongside the real language server's lenses.
        let code_lens_enabled = code_lens_from_options(params.initialization_options.as_ref());
        tracing::debug!("protocol config: code_lens_enabled={}", code_lens_enabled);

        Ok(initialize_result(
            self.live_ast.capability_json(),
            code_lens_enabled,
        ))
    }

    async fn initialized(&self, _: InitializedParams) {
        tracing::info!("loctree-lsp server initialized");

        let discovered = self.discover_workspace_paths().await;
        let root = self.workspace_root_path().await;
        let mode = root
            .as_deref()
            .map(|root| workspaces::classify_workspace(root, &discovered))
            .unwrap_or(WorkspaceMode::Standard);
        tracing::info!(
            "loctree-lsp: discovered {} sub-project(s)",
            discovered.len()
        );
        self.replace_discovered_workspaces(discovered).await;
        *self.workspace_mode.write().await = mode.clone();

        match mode {
            WorkspaceMode::Standard => {
                // Preserve the original single-repo path, then eagerly fill
                // only the remaining count/byte budget. All other discovered
                // projects stay cheap and hydrate on their first routed call.
                self.load_snapshot().await;
                self.eager_hydrate_discovered().await;
            }
            WorkspaceMode::MegaRoot {
                subproject_count,
                recommended_root,
            } => {
                self.workspaces.write().await.clear_pinned_root();
                let message = format!(
                    "loctree-lsp mega-root degraded mode: root contains {subproject_count} sub-projects; sub-workspace snapshots load on demand and the container root is not watched. Prefer a per-repo root such as {}",
                    recommended_root.display()
                );
                tracing::warn!("{message}");
                self.client.log_message(MessageType::WARNING, message).await;
            }
        }

        self.spawn_rss_sentinel().await;

        // kick off the background watcher once the initial
        // routing inventory is available. Mega-roots begin with an empty
        // subscription set and are re-armed by lazy hydration.
        if let Some(root) = root {
            self.start_watcher(root).await;
        }

        self.client
            .log_message(MessageType::INFO, "loctree-lsp ready")
            .await;
    }

    async fn shutdown(&self) -> Result<()> {
        if let Some(task) = self.rss_sentinel_task.write().await.take() {
            task.abort();
        }
        tracing::info!("loctree-lsp server shutting down");
        if let Some(handle) = self.watcher_task.write().await.take() {
            handle.abort();
        }
        if let Some(handle) = self.refresh_task.write().await.take() {
            handle.abort();
        }
        self.watcher_reload.write().await.take();
        self.watcher_scope_tx.write().await.take();
        // drop every cached live tree on shutdown so the
        // process exit doesn't leak the parser arenas.
        self.live_ast.clear();
        // drop the symbol tracker so the next process
        // start sees a clean baseline.
        self.symbol_tracker.write().await.clear();
        Ok(())
    }

    async fn execute_command(
        &self,
        params: ExecuteCommandParams,
    ) -> Result<Option<serde_json::Value>> {
        match params.command.as_str() {
            "loctree.openReport" => {
                let result = match self.workspace_root_path().await {
                    Some(root) => actions::cached_report_path(&root),
                    None => Err(actions::CachedReportError::Unavailable),
                };
                Ok(Some(match result {
                    Ok(path) => serde_json::json!({"ok": true, "report_path": path}),
                    Err(error) => serde_json::json!({"ok": false, "reason": error.reason()}),
                }))
            }
            cmd if cmd == actions::OPEN_ATLAS_CARD_COMMAND => {
                let Some(workspace_root) = self.workspace_root_path().await else {
                    let mut error = tower_lsp::jsonrpc::Error::invalid_params(
                        "loctree.openAtlasCard requires a known workspace root".to_string(),
                    );
                    error.data = Some(serde_json::json!({ "command": cmd }));
                    return Err(error);
                };
                match actions::validate_open_atlas_card_args(&params.arguments, &workspace_root) {
                    Ok(card_path) => Ok(Some(serde_json::json!({
                        "ok": true,
                        "card_path": card_path.display().to_string(),
                    }))),
                    Err(err) => {
                        let mut error = tower_lsp::jsonrpc::Error::invalid_params(err.to_string());
                        error.data = Some(serde_json::json!({ "command": cmd }));
                        Err(error)
                    }
                }
            }
            other => Err(tower_lsp::jsonrpc::Error::invalid_params(format!(
                "loctree-lsp does not handle executeCommand `{other}`"
            ))),
        }
    }

    async fn did_open(&self, params: DidOpenTextDocumentParams) {
        let uri = params.text_document.uri.clone();
        let version = params.text_document.version;
        let content = params.text_document.text.clone();
        tracing::debug!("did_open: {} ({} bytes)", uri, content.len());

        // Store document content
        self.documents.insert(uri.clone(), content.clone());

        // parse the just-opened buffer through
        // `loctree-ast` and emit `loctree/documentChanged` so agents
        // tracking edits don't have to poll for a fresh tree.
        self.update_live_ast(&uri, version, &content).await;

        // Trigger diagnostics
        self.publish_diagnostics(uri).await;
    }

    async fn did_change(&self, params: DidChangeTextDocumentParams) {
        let uri = params.text_document.uri.clone();
        let version = params.text_document.version;
        tracing::debug!(
            "did_change: {} ({} events)",
            uri,
            params.content_changes.len()
        );

        if params.content_changes.is_empty() {
            return;
        }

        // INCREMENTAL sync. Each event carries either a
        // `range`-scoped delta (per-edit `InputEdit` translation +
        // tree-sitter incremental reparse) or a range-less full-text
        // replacement (the store falls back to a full parse). The
        // helper keeps the legacy `documents` cache aligned with the
        // post-edit buffer.
        self.apply_live_ast_changes(&uri, version, &params.content_changes)
            .await;
    }

    async fn did_save(&self, params: DidSaveTextDocumentParams) {
        let uri = params.text_document.uri.clone();
        tracing::debug!("did_save: {}", uri);

        // Keep the live tree aligned with the saved buffer. Diagnostics
        // wait for the single-flight refresh worker, not this keystroke.
        if let Some(text) = params.text {
            self.documents.insert(uri.clone(), text.clone());
            self.update_live_ast(&uri, -1, &text).await;
        }
        let text = self.documents.get(&uri).map(|doc| doc.clone());
        let Some(text) = text else {
            return;
        };
        let Some(root) = self.workspace_root_path().await else {
            return;
        };
        let path = uri
            .to_file_path()
            .unwrap_or_else(|_| PathBuf::from(uri.path()));
        self.refresh.enqueue(crate::refresh::SavedFile {
            root,
            path,
            uri,
            digest: crate::refresh::content_digest(&text),
        });
        self.spawn_refresh_worker().await;
    }

    async fn did_close(&self, params: DidCloseTextDocumentParams) {
        let uri = params.text_document.uri.clone();
        tracing::debug!("did_close: {}", uri);

        // Remove from document cache
        self.documents.remove(&uri);

        // drop the live tree so future `astQuery` calls
        // for this file fall back to the on-disk reparse path.
        self.live_ast.remove(&uri);

        // drop the symbol tracker entry so a future open
        // diffs against an empty baseline (every symbol fires `added`).
        {
            let mut tracker = self.symbol_tracker.write().await;
            tracker.remove(&uri);
        }

        // Clear cached diagnostics
        self.cached_diagnostics.remove(&uri);

        // Publish empty diagnostics to clear any shown in the editor
        self.client.publish_diagnostics(uri, vec![], None).await;
    }

    async fn did_change_configuration(&self, _params: DidChangeConfigurationParams) {
        tracing::debug!("did_change_configuration");
    }

    async fn code_action(&self, params: CodeActionParams) -> Result<Option<CodeActionResponse>> {
        let uri = params.text_document.uri.clone();
        let range = params.range;
        tracing::debug!("code_action: {} at {:?}", uri, range);

        let mut code_actions: Vec<CodeActionOrCommand> = Vec::new();
        let file_path = uri.path();

        // Get document content for symbol detection
        let content = self.documents.get(&uri).map(|doc| doc.clone());

        let routed = self.root_query_snapshot().await;
        if !routed.is_loaded().await || routed.needs_query() {
            return Ok(None);
        }
        let policy = self.severity.read().await.clone();
        let diagnostics_in_range: Vec<_> =
            diagnostics::collect_diagnostics(&routed, file_path, &policy)
                .await
                .into_iter()
                .filter(|diag| ranges_overlap(&diag.range, &range))
                .collect();

        // Get workspace root for quickfix actions
        let workspace_root = self.workspace_root.read().await;
        let root = workspace_root.as_deref();

        // Add quickfix actions for diagnostics (cycles, dead exports)
        for diag in &diagnostics_in_range {
            if let Some(NumberOrString::String(code)) = &diag.code {
                match code.as_str() {
                    code if code == DiagnosticCode::CircularImport.as_str() || code == "cycle" => {
                        // Add quickfix actions for cycles
                        let quickfix_actions = actions::cycle_fixes(diag, &uri);
                        for action in quickfix_actions {
                            code_actions.push(CodeActionOrCommand::CodeAction(action));
                        }

                        // Get cycle info from snapshot and add cycle refactors
                        let cycles = routed.cycles_for_file(file_path).await;
                        for cycle in cycles {
                            let cycle_actions = actions::cycle_refactors(file_path, &cycle.files);
                            for action in cycle_actions {
                                code_actions.push(CodeActionOrCommand::CodeAction(action));
                            }
                        }
                    }
                    code if code == DiagnosticCode::DeadExport.as_str() => {
                        // Add quickfix actions for dead exports
                        let quickfix_actions = actions::dead_export_fixes(diag, &uri, root);
                        for action in quickfix_actions {
                            code_actions.push(CodeActionOrCommand::CodeAction(action));
                        }

                        // Extract symbol from diagnostic message for refactor actions
                        if let Some(symbol) = extract_symbol_from_diagnostic(&diag.message) {
                            let export_actions = actions::export_refactors(&symbol, &uri, 0);
                            for action in export_actions {
                                code_actions.push(CodeActionOrCommand::CodeAction(action));
                            }
                        }
                    }
                    _ => {}
                }
            }

            // offer "Open Context Atlas card" for any diagnostic
            // whose code maps to a card. Atlas-missing → silent (no broken
            // link). Resolves the workspace root each iteration so we
            // don't hold the lock across the whole `for` body.
            if let Some(root_str) = root {
                let workspace_path = std::path::Path::new(root_str);
                if let Some(action) = actions::atlas_card_action(diag, workspace_path) {
                    code_actions.push(CodeActionOrCommand::CodeAction(action));
                }
            }
        }

        // Release workspace root lock before further async operations
        drop(workspace_root);

        // Add file-level refactoring actions
        let consumers = routed.find_references(file_path, None).await;
        let file_actions = actions::file_refactors(&uri, file_path, consumers.len());
        for action in file_actions {
            code_actions.push(CodeActionOrCommand::CodeAction(action));
        }

        // Add symbol-specific refactoring actions if cursor is on a symbol
        if let Some(ref content) = content
            && let Some(symbol) = get_word_at_position(content, range.start)
        {
            // Find how many files import this symbol
            let references = routed.find_references(file_path, Some(&symbol)).await;
            let symbol_actions = actions::export_refactors(&symbol, &uri, references.len());
            for action in symbol_actions {
                code_actions.push(CodeActionOrCommand::CodeAction(action));
            }
        }

        if code_actions.is_empty() {
            Ok(None)
        } else {
            Ok(Some(code_actions))
        }
    }

    async fn code_lens(&self, params: CodeLensParams) -> Result<Option<Vec<CodeLens>>> {
        let uri = params.text_document.uri.clone();
        let file_path = uri.path();
        tracing::debug!("code_lens: {}", file_path);

        let text = self.documents.get(&uri).map(|doc| doc.clone());
        let routed = self.root_query_snapshot().await;
        let lenses =
            code_lens::code_lens_for_file_with_text(&routed, file_path, text.as_deref()).await;
        if lenses.is_empty() {
            Ok(None)
        } else {
            Ok(Some(lenses))
        }
    }

    async fn code_lens_resolve(&self, mut lens: CodeLens) -> Result<CodeLens> {
        let Some(path) = lens
            .data
            .as_ref()
            .filter(|data| data.get("kind").and_then(|value| value.as_str()) == Some("blast"))
            .and_then(|data| data.get("path"))
            .and_then(|value| value.as_str())
            .map(str::to_string)
        else {
            return Ok(lens);
        };
        let Some((title, generation)) = self.resolved_blast_title(&path).await else {
            lens.command = None;
            lens.data = None;
            return Ok(lens);
        };
        if let Some(data) = lens.data.as_mut() {
            data["generation"] = generation.into();
        }
        if let Some(command) = lens.command.as_mut() {
            command.title = title;
        }
        Ok(lens)
    }

    async fn hover(&self, params: HoverParams) -> Result<Option<Hover>> {
        let uri = params.text_document_position_params.text_document.uri;
        let position = params.text_document_position_params.position;
        let file_path = uri.path().to_string();
        let routed = self.root_query_snapshot().await;
        let Some(guard) = routed.get().await else {
            return Ok(None);
        };
        let Some(loaded) = guard
            .as_ref()
            .filter(|loaded| Self::blast_hover_position(loaded, &file_path, position))
        else {
            return Ok(None);
        };
        let (title, _) = Self::blast_title(loaded, &file_path);
        Ok(Some(Hover {
            contents: HoverContents::Markup(MarkupContent {
                kind: MarkupKind::PlainText,
                value: title,
            }),
            range: None,
        }))
    }
}

/// Check if two ranges overlap
fn ranges_overlap(a: &Range, b: &Range) -> bool {
    // Ranges overlap if neither is completely before or after the other
    !(a.end.line < b.start.line
        || (a.end.line == b.start.line && a.end.character < b.start.character)
        || b.end.line < a.start.line
        || (b.end.line == a.start.line && b.end.character < a.start.character))
}

/// Extract symbol name from diagnostic message
///
/// Parses messages like "Export 'foo' is unused (0 imports)" to extract "foo"
fn extract_symbol_from_diagnostic(message: &str) -> Option<String> {
    // Look for text between single quotes
    let start = message.find('\'')?;
    let rest = &message[start + 1..];
    let end = rest.find('\'')?;
    Some(rest[..end].to_string())
}

/// Keep editor startup on the shared generation, profile and content authority.
fn is_snapshot_stale(snapshot: &Snapshot, project: &Path) -> bool {
    snapshot.is_stale(project)
}

/// Per-workspace diff-session map shared between Backend and the
/// watcher loop. Aliased to dodge clippy's `type_complexity`
/// complaint without losing the explicit `Arc<RwLock<DiffSession>>`
/// nesting that gives each workspace independent locking.
type DiffSessionMap = Arc<RwLock<HashMap<PathBuf, Arc<RwLock<DiffSession>>>>>;

/// helper: lift the current snapshot out of `state` and
/// install it as the `last_scan` baseline for the workspace at `root`
/// before the watcher reloads. No-op when the workspace currently has
/// no loaded snapshot — the next reload will bootstrap the baseline
/// directly.
async fn rotate_last_scan(state: &SnapshotState, sessions: &DiffSessionMap, root: &Path) {
    let snapshot_arc = {
        let guard = match state.get().await {
            Some(g) => g,
            None => return,
        };
        match guard.as_ref() {
            Some(loaded) => Arc::new(loaded.snapshot.clone()),
            None => return,
        }
    };

    let canonical = workspaces::canonicalize(root);
    let mut sessions = sessions.write().await;
    let session_handle = sessions
        .entry(canonical)
        .or_insert_with(|| Arc::new(RwLock::new(DiffSession::default())))
        .clone();
    drop(sessions);
    session_handle.write().await.set_last_scan(snapshot_arc);
}

/// Build a [`WorkspaceInfo`] row from a [`SnapshotState`] + workspace
/// path. Helper used by the `loctree/workspaces` handler — keeps the
/// per-workspace serialization shape in one place so root and
/// sub-projects render identically.
async fn workspace_info(state: &SnapshotState, root: &Path, is_root: bool) -> WorkspaceInfo {
    let canonical = workspaces::canonicalize(root);
    let snapshot_age_seconds = workspaces::snapshot_age(&canonical);

    let guard = if state.needs_query() {
        None
    } else {
        state.get().await
    };
    let (has_snapshot, files, languages) = match guard {
        Some(g) => match g.as_ref() {
            Some(loaded) => {
                let mut langs: Vec<String> =
                    loaded.snapshot.metadata.languages.iter().cloned().collect();
                langs.sort();
                (true, loaded.snapshot.files.len(), langs)
            }
            None => (false, 0, Vec::new()),
        },
        None => (false, 0, Vec::new()),
    };

    WorkspaceInfo {
        root: canonical.display().to_string(),
        is_root,
        has_snapshot,
        files,
        languages,
        snapshot_age_seconds,
    }
}

/// A WAL write may precede COMMIT, follow a checkpoint, or come from our
/// own scan. Probe just the committed generation before decoding a graph.
async fn checkout_changed(state: &SnapshotState, root: &Path) -> bool {
    let project = root.to_path_buf();
    let probe =
        tokio::task::spawn_blocking(move || crate::snapshot::checkout_revision(&project)).await;
    match probe {
        Ok(Ok(Some(revision))) => !state.get().await.is_some_and(|guard| {
            guard
                .as_ref()
                .and_then(|loaded| loaded.snapshot.committed_revision())
                == Some(&revision)
        }),
        Ok(Ok(None)) => state.get().await.is_some_and(|guard| {
            guard
                .as_ref()
                .is_some_and(|loaded| loaded.snapshot.committed_revision().is_some())
        }),
        // Let the normal load and backoff path handle read errors.
        Ok(Err(_)) | Err(_) => true,
    }
}

fn prefer_enospc(current: RescanFailureReason, next: RescanFailureReason) -> RescanFailureReason {
    if current == RescanFailureReason::Enospc || next == RescanFailureReason::Enospc {
        RescanFailureReason::Enospc
    } else {
        next
    }
}

/// Run loctree scan in-process using library API.
///
/// Uses the same acquisition/freshness authority as CLI and MCP. Quiet mode
/// prevents stdout pollution (LSP uses stdio for JSON-RPC).
struct ScanCompletion {
    stats: ScanStats,
    snapshot: Snapshot,
}

impl ScanCompletion {
    fn from_snapshot(snapshot: Snapshot) -> Self {
        let total_files = snapshot.metadata.file_count.max(snapshot.files.len());
        Self {
            stats: ScanStats {
                files_processed: total_files,
                total_files,
            },
            snapshot,
        }
    }

    async fn install_committed(
        self,
        state: &SnapshotState,
        client: &Client,
        root: &Path,
        requested_at: u64,
    ) -> bool {
        if let Some(warning) = self.snapshot.scan_warning() {
            client.log_message(MessageType::WARNING, warning).await;
            drop(self);
            crate::memory::release_unused_allocator_memory();
            return false;
        }
        state
            .install_query(root, self.snapshot, requested_at)
            .await
            .is_ok()
    }
}

async fn run_scan(project: &Path) -> anyhow::Result<ScanCompletion> {
    run_scan_for_event(project, false, None).await
}

async fn run_scan_for_event(
    project: &Path,
    fresh: bool,
    previous: Option<loctree::snapshot_db::SnapshotRevision>,
) -> anyhow::Result<ScanCompletion> {
    let project = project.to_path_buf();
    let deadline = loctree::snapshot::snapshot_wait_deadline();
    let request = loctree::snapshot::QueryScanRequest::observe(&project);
    tokio::task::spawn_blocking(move || {
        // LSP receives an explicit workspace root from the client. Treat that
        // path as authoritative so non-git folders do not fall back to the
        // daemon process CWD and write the snapshot under the wrong project id.
        let snapshot = loctree::snapshot::acquire_snapshot_for_request(
            std::slice::from_ref(&project),
            loctree::snapshot::SnapshotReusePolicy::Strict,
            &loctree::snapshot::AcquireOptions {
                fresh: fresh && previous.is_none(),
                refresh_after: previous,
                quiet: true,
                print_scan_summary: false,
                strategy: loctree::snapshot::SnapshotRootStrategy::Exact,
                ..Default::default()
            },
            deadline,
            Some(&request),
            || Ok(()),
        )
        .map_err(|e| anyhow::anyhow!("Scan failed: {}", e))?;
        Ok(ScanCompletion::from_snapshot(snapshot))
    })
    .await?
}

#[cfg(test)]
mod blast_tests {
    use super::*;

    #[tokio::test]
    async fn blast_stays_on_loaded_generation_until_reload() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let mut graph = Snapshot::new(vec![root.display().to_string()]);
        for path in ["lib.rs", "a.rs", "b.rs"] {
            graph.files.push(loctree::types::FileAnalysis {
                path: path.into(),
                is_test: path == "b.rs",
                ..Default::default()
            });
        }
        let edge = |from: &str| loctree::snapshot::GraphEdge {
            from: from.into(),
            to: "lib.rs".into(),
            label: "use".into(),
        };
        graph.edges.push(edge("a.rs"));
        graph.save(&root).unwrap();
        let (service, _socket) = tower_lsp::LspService::new(Backend::new);
        let backend = service.inner();
        backend.snapshot.load(&root).await.unwrap();
        let first = loctree::snapshot_db::CheckoutStore::status(&root)
            .unwrap()
            .generation;

        graph.edges.push(edge("b.rs"));
        graph.save(&root).unwrap();
        let second = loctree::snapshot_db::CheckoutStore::status(&root)
            .unwrap()
            .generation;
        assert!(second > first);
        let before = backend.resolved_blast_title("lib.rs").await.unwrap().0;
        let lenses = code_lens::code_lens_for_file(&backend.snapshot, "lib.rs").await;
        backend.snapshot.reload().await.unwrap();
        let after = backend.resolved_blast_title("lib.rs").await.unwrap().0;
        assert_eq!(before, "1 direct importer · 1 transitive · 0 tests");
        assert_eq!(after, "2 direct importers · 2 transitive · 1 test");
        assert_eq!(lenses[0].data.as_ref().unwrap()["generation"], first);
        let absolute = root.join("lib.rs");
        let resolved = backend
            .resolved_blast_title(absolute.to_str().unwrap())
            .await
            .unwrap();
        assert_eq!(resolved, (after, second));
        let updated = backend.code_lens_resolve(lenses[0].clone()).await.unwrap();
        assert_eq!(updated.data.unwrap()["generation"], second);
    }
}

#[cfg(test)]
mod refresh_worker_tests {
    use super::*;

    #[tokio::test]
    async fn checkout_reload_requires_a_new_committed_generation() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let state = SnapshotState::new();
        let mut graph = Snapshot::new(vec![root.display().to_string()]);
        assert!(!checkout_changed(&state, &root).await);
        graph.save(&root).unwrap();
        assert!(checkout_changed(&state, &root).await);
        state.load(&root).await.unwrap();
        assert!(!checkout_changed(&state, &root).await);
        graph.files.push(loctree::types::FileAnalysis {
            path: "published.rs".into(),
            ..Default::default()
        });
        graph.save(&root).unwrap();
        assert!(checkout_changed(&state, &root).await);
        state.load(&root).await.unwrap();
        assert!(!checkout_changed(&state, &root).await);
    }

    #[tokio::test]
    async fn status_recovers_publication_missed_before_watcher_attached() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let mut graph = Snapshot::new(vec![root.display().to_string()]);
        graph.save(&root).unwrap();
        let (service, _socket) =
            tower_lsp::LspService::new(|client| Backend::with_root(client, root.clone()));
        let backend = service.inner();
        backend.snapshot.load(&root).await.unwrap();

        // No OS event is required for a publication in the startup gap.
        graph.files.push(loctree::types::FileAnalysis {
            path: "new.rs".into(),
            ..Default::default()
        });
        graph.save(&root).unwrap();
        backend.start_watcher(root.clone()).await;
        let status = backend.status(None).await.unwrap();
        assert_eq!(status["generation"], 2);
        tokio::time::timeout(std::time::Duration::from_secs(4), async {
            loop {
                if backend
                    .snapshot
                    .get()
                    .await
                    .unwrap()
                    .as_ref()
                    .unwrap()
                    .generation
                    == 2
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("the watcher reloaded the published graph without a scan");
        backend.shutdown().await.unwrap();
        assert_eq!(
            loctree::snapshot_db::CheckoutStore::status(&root)
                .unwrap()
                .generation,
            2
        );
    }

    #[tokio::test]
    async fn status_tracks_store_without_save_or_manual_refresh() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let mut graph = Snapshot::new(vec![root.display().to_string()]);
        graph.save(&root).unwrap();
        let (service, _socket) =
            tower_lsp::LspService::new(|client| Backend::with_root(client, root.clone()));
        let backend = service.inner();
        backend.snapshot.load(&root).await.unwrap();
        let first = backend.status(None).await.unwrap();
        assert_eq!(first["exists"], true);
        assert_eq!(first["stale"], false);
        assert_eq!(first["generation"], 1);
        graph.files.push(loctree::types::FileAnalysis {
            path: "new.rs".into(),
            ..Default::default()
        });
        graph.save(&root).unwrap();
        backend.snapshot.reload().await.unwrap();
        let next = backend.status(None).await.unwrap();
        assert_eq!(next["generation"], 2);
        assert_eq!(next["queue_depth"], 0);
    }

    #[tokio::test]
    async fn manual_reload_rechecks_saved_digests_without_pending_files() {
        use crate::refresh::{RefreshBatch, SavedFile, content_digest};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let mut graph = Snapshot::new(vec![root.display().to_string()]);
        graph.files.push(loctree::types::FileAnalysis {
            path: "a.rs".into(),
            content_hash: content_digest("old"),
            ..Default::default()
        });
        graph.save(&root).unwrap();
        let (service, _socket) =
            tower_lsp::LspService::new(|client| Backend::with_root(client, root.clone()));
        let backend = service.inner();
        let path = root.join("a.rs");
        let saved = SavedFile {
            root: root.clone(),
            uri: Url::from_file_path(&path).unwrap(),
            path,
            digest: content_digest("saved"),
        };
        let apply = |files| {
            apply_refresh_batch(
                &backend.refresh,
                &backend.snapshot,
                &backend.client,
                &backend.severity,
                &backend.cached_diagnostics,
                &backend.documents,
                RefreshBatch {
                    files,
                    reload: true,
                    root: Some(root.clone()),
                },
            )
        };
        apply(vec![saved]).await;
        assert!(backend.refresh.status().stale);
        graph.files[0].content_hash = content_digest("still different");
        graph.save(&root).unwrap();
        apply(vec![]).await;
        assert!(backend.refresh.status().stale);
        graph.files[0].content_hash = content_digest("saved");
        graph.save(&root).unwrap();
        apply(vec![]).await;
        assert!(!backend.refresh.status().stale);
        graph.files.clear();
        graph.save(&root).unwrap();
        assert_eq!(backend.status(None).await.unwrap()["stale"], true);
    }

    /// While a newer scan is still needed, the known problems stay on screen.
    #[tokio::test]
    async fn a_save_during_a_pending_scan_keeps_the_known_problems() {
        use crate::refresh::{RefreshBatch, SavedFile, content_digest};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        Snapshot::new(vec![root.display().to_string()])
            .save(&root)
            .unwrap();
        let (service, _socket) =
            tower_lsp::LspService::new(|client| Backend::with_root(client, root.clone()));
        let backend = service.inner();
        backend.snapshot.load(&root).await.unwrap();
        let path = root.join("a.ts");
        let uri = Url::from_file_path(&path).unwrap();
        let known = vec![Diagnostic {
            message: "known problem".into(),
            ..Default::default()
        }];
        backend.documents.insert(uri.clone(), "text".into());
        backend
            .cached_diagnostics
            .insert(uri.clone(), known.clone());
        backend.snapshot.require_query();
        apply_refresh_batch(
            &backend.refresh,
            &backend.snapshot,
            &backend.client,
            &backend.severity,
            &backend.cached_diagnostics,
            &backend.documents,
            RefreshBatch {
                files: vec![SavedFile {
                    root: root.clone(),
                    uri: uri.clone(),
                    path,
                    digest: content_digest("text"),
                }],
                reload: false,
                root: Some(root.clone()),
            },
        )
        .await;
        let shown = backend.cached_diagnostics.get(&uri).unwrap().clone();
        assert_eq!(shown, known);
    }

    #[tokio::test]
    async fn worker_tracks_open_documents_and_updates_backend_cache() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        Snapshot::new(vec![root.display().to_string()])
            .save(&root)
            .unwrap();
        let (service, _socket) =
            tower_lsp::LspService::new(|client| Backend::with_root(client, root.clone()));
        let backend = service.inner();
        let closed = Url::from_file_path(root.join("old.rs")).unwrap();
        let opened = Url::from_file_path(root.join("new.rs")).unwrap();
        backend.documents.insert(closed.clone(), String::new());
        backend.spawn_refresh_worker().await;

        // Close a saved document during debounce and open another after spawn.
        backend.refresh.enqueue(crate::refresh::SavedFile {
            root: root.clone(),
            path: root.join("old.rs"),
            uri: closed.clone(),
            digest: crate::refresh::content_digest(""),
        });
        backend.documents.remove(&closed);
        backend.documents.insert(opened.clone(), String::new());
        backend.refresh.request_reload(root);
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while backend.refresh.status().queue_depth != 0 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("worker finished");
        assert!(backend.snapshot.is_loaded().await);
        assert!(backend.cached_diagnostics.contains_key(&opened));
        assert!(!backend.cached_diagnostics.contains_key(&closed));
        backend.shutdown().await.unwrap();
    }
}

#[cfg(test)]
mod capability_tests {
    use super::*;

    fn doc_changed_cap() -> serde_json::Value {
        LiveAstStore::new().capability_json()
    }

    #[test]
    fn code_lens_provider_absent_by_default() {
        let caps = server_capabilities(doc_changed_cap(), false);
        assert!(caps.code_lens_provider.is_none());
    }

    #[test]
    fn code_lens_provider_present_when_opted_in() {
        let caps = server_capabilities(doc_changed_cap(), true);
        assert!(caps.code_lens_provider.is_some());
    }

    #[test]
    fn static_initialize_result_keeps_code_lens_off() {
        let result = static_initialize_result();
        assert!(result.capabilities.code_lens_provider.is_none());
    }

    #[test]
    #[cfg(unix)]
    fn scan_completion_keeps_disk_generation_pinned_after_graph_is_dropped() {
        // A cached JSON fixture exercises the shared lease on the publication.
        let project = tempfile::tempdir().expect("project");
        let root = project.path().canonicalize().expect("canonical root");
        let path = Snapshot::snapshot_path(&root);
        std::fs::create_dir_all(path.parent().expect("cache bucket"))
            .expect("fixture cache directory");
        let snapshot = Snapshot::new(vec![root.display().to_string()]);
        std::fs::write(
            &path,
            serde_json::to_vec(&snapshot).expect("fixture snapshot"),
        )
        .expect("write fixture");
        let loaded = loctree::snapshot::acquire_snapshot(
            std::slice::from_ref(&root),
            loctree::snapshot::SnapshotReusePolicy::TrustExisting,
            &loctree::snapshot::AcquireOptions {
                no_scan: true,
                quiet: true,
                strategy: loctree::snapshot::SnapshotRootStrategy::Exact,
                ..Default::default()
            },
        )
        .expect("read-only acquisition");
        let probe = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .expect("lease probe");
        assert!(
            probe.try_lock().is_err(),
            "acquired graph owns a real disk lease"
        );
        let completion = ScanCompletion::from_snapshot(loaded);
        assert!(
            probe.try_lock().is_err(),
            "handoff retains the lease while the next load waits"
        );
        drop(completion);
        // Parallel stdio tests may transiently inherit descriptors between
        // spawn and exec. A lock is released after the last duplicated or
        // inherited descriptor closes, so test eventual release with a bound.
        let deadline = Instant::now() + std::time::Duration::from_secs(1);
        loop {
            match probe.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(error) => panic!("completion did not release its handoff lease: {error}"),
            }
        }
    }
}
