//! Save-driven single-flight refresh.
//!
//! Typing never reaches this module. `did_save` coalesces paths into one
//! trailing-debounced job per process: at most one active pass, plus the
//! saves that arrived during that pass as a single catch-up. The job reads
//! `CheckoutStore` and records a per-file delta. It does not scan the tree.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::sync::Notify;
use tower_lsp::lsp_types::Url;

/// Trailing debounce. Saves inside this window collapse into one job.
pub const MIN_DEBOUNCE: Duration = Duration::from_millis(750);

/// One saved buffer waiting for the refresh job.
#[derive(Debug, Clone)]
pub struct SavedFile {
    pub root: PathBuf,
    pub path: PathBuf,
    pub uri: Url,
    pub digest: String,
}

/// In-memory delta of one file against a store generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileOverlay {
    pub generation: u64,
    pub digest: String,
    pub store_hash: Option<String>,
    pub drifted: bool,
}

impl FileOverlay {
    fn new(generation: u64, digest: String, store_hash: Option<String>) -> Self {
        let drifted = store_hash.as_ref() != Some(&digest);
        Self {
            generation,
            digest,
            store_hash,
            drifted,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RefreshStatus {
    pub store_path: Option<String>,
    pub generation: u64,
    pub stale: bool,
    pub exists: bool,
    pub last_refresh_ms: u64,
    pub queue_depth: usize,
}

struct Inner {
    pending: BTreeMap<PathBuf, SavedFile>,
    active: bool,
    last_touch: Option<Instant>,
    last_digest: HashMap<PathBuf, String>,
    overlay: HashMap<PathBuf, FileOverlay>,
    last_refresh_ms: u64,
    store_path: Option<PathBuf>,
    generation: u64,
    stale: bool,
    exists: bool,
    reload_all: bool,
    reload_root: Option<PathBuf>,
}

impl Inner {
    fn record_store(
        &mut self,
        store_path: Option<PathBuf>,
        generation: u64,
        stale: bool,
        exists: bool,
    ) {
        self.store_path = store_path;
        self.generation = generation;
        self.stale = stale;
        self.exists = exists;
    }
}

/// One coalesced pass. `reload` asks the worker to re-read the store.
#[derive(Debug)]
pub struct RefreshBatch {
    pub files: Vec<SavedFile>,
    pub reload: bool,
    pub root: Option<PathBuf>,
}

/// What the async loop should do after looking at the coordinator.
#[derive(Debug)]
pub enum RefreshPoll {
    /// Nothing queued. Wait for the next save.
    Idle,
    /// A save arrived, but the trailing window has not elapsed.
    Wait(Duration),
    /// One coalesced batch. The caller must [`RefreshCoordinator::finish`] it.
    Ready(RefreshBatch),
}

/// Process-wide save coalescer. The async loop is the only consumer.
#[derive(Clone)]
pub struct RefreshCoordinator {
    inner: Arc<Mutex<Inner>>,
    wake: Arc<Notify>,
    // Serialize status requests with refresh reads without blocking enqueue.
    store_read: Arc<Mutex<()>>,
}

impl Default for RefreshCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

impl RefreshCoordinator {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                pending: BTreeMap::new(),
                active: false,
                last_touch: None,
                last_digest: HashMap::new(),
                overlay: HashMap::new(),
                last_refresh_ms: 0,
                store_path: None,
                generation: 0,
                stale: true,
                exists: false,
                reload_all: false,
                reload_root: None,
            })),
            wake: Arc::new(Notify::new()),
            store_read: Arc::new(Mutex::new(())),
        }
    }

    /// Queue a save. Identical digests already applied for the current
    /// generation are dropped. A second save of a path replaces the first.
    pub fn enqueue(&self, file: SavedFile) {
        {
            let mut guard = self.lock();
            if !guard.active
                && guard.last_digest.get(&file.path) == Some(&file.digest)
                && guard
                    .overlay
                    .get(&file.path)
                    .is_some_and(|overlay| overlay.generation == guard.generation)
            {
                return;
            }
            guard.last_touch = Some(Instant::now());
            guard.pending.insert(file.path.clone(), file);
        }
        self.wake.notify_one();
    }

    /// Manual `loctree/refresh`. Same single-flight worker as saves.
    pub fn request_reload(&self, root: PathBuf) {
        {
            let mut guard = self.lock();
            guard.reload_all = true;
            guard.reload_root = Some(root);
            guard.last_touch = Some(Instant::now());
        }
        self.wake.notify_one();
    }

    pub fn poll(&self, now: Instant) -> RefreshPoll {
        let mut guard = self.lock();
        if guard.active || (guard.pending.is_empty() && !guard.reload_all) {
            return RefreshPoll::Idle;
        }
        let touched = guard.last_touch.unwrap_or(now);
        let ready_at = touched + MIN_DEBOUNCE;
        if now < ready_at {
            return RefreshPoll::Wait(ready_at.saturating_duration_since(now));
        }
        let files = std::mem::take(&mut guard.pending).into_values().collect();
        let reload = guard.reload_all;
        let root = guard.reload_root.take();
        guard.reload_all = false;
        guard.active = true;
        RefreshPoll::Ready(RefreshBatch {
            files,
            reload,
            root,
        })
    }

    pub fn finish(&self, elapsed: Duration, applied: &[(PathBuf, String)]) {
        let mut guard = self.lock();
        guard.active = false;
        guard.last_refresh_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
        for (path, digest) in applied {
            guard.last_digest.insert(path.clone(), digest.clone());
        }
    }

    /// Refresh store metadata on demand. Only new saves need point reads
    /// until the store changes or the user requests a full reload.
    pub(crate) async fn sync_store(&self, root: &Path, saved: &[(PathBuf, String)], reload: bool) {
        let coordinator = self.clone();
        let root = root.to_owned();
        let saved = saved.to_vec();
        let result = tokio::task::spawn_blocking(move || {
            let _read = coordinator
                .store_read
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            if let Err(err) = coordinator.read_store(&root, &saved, reload) {
                tracing::warn!("loctree-lsp: checkout status failed: {err}");
                // Keep the latest saves for retry, even if the store is unreadable.
                let mut guard = coordinator.lock();
                guard.stale = true;
                for (path, digest) in saved {
                    guard
                        .overlay
                        .insert(path, FileOverlay::new(0, digest, None));
                }
            }
        })
        .await;
        if let Err(err) = result {
            tracing::warn!("loctree-lsp: checkout status task failed: {err}");
            self.lock().stale = true;
        }
    }

    fn read_store(
        &self,
        root: &Path,
        saved: &[(PathBuf, String)],
        reload: bool,
    ) -> std::io::Result<()> {
        loctree::snapshot_db::CheckoutStore::with_status(root, |status, store| {
            let mut digests = HashMap::new();
            {
                let guard = self.lock();
                if reload || guard.generation != status.generation || guard.stale {
                    for (path, item) in &guard.overlay {
                        digests.insert(path.clone(), item.digest.clone());
                    }
                }
            }
            digests.extend(saved.iter().cloned());
            let mut updates = Vec::with_capacity(digests.len());
            for (path, digest) in digests {
                let hash = match store {
                    Some(store) => store.content_hash(&relative_to_root(root, &path))?,
                    None => None,
                };
                updates.push((path, FileOverlay::new(status.generation, digest, hash)));
            }
            // Publish the generation and its comparisons together. No queue
            // lock is held while SQLite is running.
            let mut guard = self.lock();
            guard.record_store(
                Some(status.db_path),
                status.generation,
                status.stale,
                status.exists,
            );
            guard.overlay.extend(updates);
            Ok(())
        })
    }

    pub fn record_store(
        &self,
        store_path: Option<PathBuf>,
        generation: u64,
        stale: bool,
        exists: bool,
    ) {
        self.lock()
            .record_store(store_path, generation, stale, exists);
    }

    pub fn record_overlay(&self, path: PathBuf, overlay: FileOverlay) {
        self.lock().overlay.insert(path, overlay);
    }

    pub fn status(&self) -> RefreshStatus {
        let guard = self.lock();
        RefreshStatus {
            store_path: guard
                .store_path
                .as_ref()
                .map(|path| path.display().to_string()),
            generation: guard.generation,
            stale: guard.stale || guard.overlay.values().any(|item| item.drifted),
            exists: guard.exists,
            last_refresh_ms: guard.last_refresh_ms,
            queue_depth: guard.pending.len() + usize::from(guard.active),
        }
    }

    pub fn status_json(&self) -> serde_json::Value {
        serde_json::to_value(self.status()).unwrap_or_else(|_| serde_json::json!({}))
    }

    pub async fn notified(&self) {
        self.wake.notified().await;
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|err| err.into_inner())
    }
}

/// SHA-256 hex of the saved buffer. Matches `FileAnalysis::content_hash`.
pub fn content_digest(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Repository-relative path used for checkout point queries.
pub fn relative_to_root(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn saved(path: &str, digest: &str) -> SavedFile {
        SavedFile {
            root: PathBuf::from("/repo"),
            path: PathBuf::from(path),
            uri: Url::parse("file:///repo/src/lib.rs").expect("uri"),
            digest: digest.to_string(),
        }
    }

    #[test]
    fn trailing_debounce_holds_the_batch() {
        let coord = RefreshCoordinator::new();
        coord.enqueue(saved("/repo/src/lib.rs", "abc"));
        // `enqueue` stamps `Instant::now()`. A clock captured before that
        // call sits before the stamp, so the wait is longer than the window.
        let touched = Instant::now();
        match coord.poll(touched) {
            RefreshPoll::Wait(wait) => assert!(wait <= MIN_DEBOUNCE),
            other => panic!("expected a debounce wait, got {other:?}"),
        }
        match coord.poll(touched + MIN_DEBOUNCE) {
            RefreshPoll::Ready(batch) => {
                assert_eq!(batch.files.len(), 1);
                assert_eq!(batch.files[0].digest, "abc");
            }
            other => panic!("expected the coalesced batch, got {other:?}"),
        }
        // The job is active: a concurrent poll must not start a second one.
        assert!(matches!(
            coord.poll(touched + MIN_DEBOUNCE + Duration::from_secs(5)),
            RefreshPoll::Idle
        ));
    }

    #[test]
    fn identical_digest_is_deduped_after_apply() {
        let coord = RefreshCoordinator::new();
        coord.enqueue(saved("/repo/src/lib.rs", "abc"));
        let touched = Instant::now();
        let RefreshPoll::Ready(batch) = coord.poll(touched + MIN_DEBOUNCE) else {
            panic!("batch");
        };
        coord.finish(
            Duration::from_millis(12),
            &[(batch.files[0].path.clone(), batch.files[0].digest.clone())],
        );
        coord.record_store(Some(PathBuf::from("/cache/snapshot.db")), 4, false, true);
        coord.record_overlay(
            PathBuf::from("/repo/src/lib.rs"),
            FileOverlay {
                generation: 4,
                digest: "abc".into(),
                store_hash: Some("abc".into()),
                drifted: false,
            },
        );
        coord.enqueue(saved("/repo/src/lib.rs", "abc"));
        assert!(matches!(
            coord.poll(Instant::now() + MIN_DEBOUNCE),
            RefreshPoll::Idle
        ));
        let status = coord.status();
        assert_eq!(status.generation, 4);
        assert_eq!(status.last_refresh_ms, 12);
        assert!(!status.stale);
        assert_eq!(status.queue_depth, 0);
    }

    #[test]
    fn a_save_during_the_job_is_one_catch_up() {
        let coord = RefreshCoordinator::new();
        coord.enqueue(saved("/repo/src/lib.rs", "one"));
        let touched = Instant::now();
        assert!(matches!(
            coord.poll(touched + MIN_DEBOUNCE),
            RefreshPoll::Ready(_)
        ));
        coord.enqueue(saved("/repo/src/lib.rs", "two"));
        coord.enqueue(saved("/repo/src/main.rs", "three"));
        coord.finish(Duration::from_millis(1), &[]);
        match coord.poll(Instant::now() + MIN_DEBOUNCE) {
            RefreshPoll::Ready(batch) => {
                assert_eq!(batch.files.len(), 2, "one catch-up pass, two paths")
            }
            other => panic!("expected catch-up, got {other:?}"),
        }
    }

    #[test]
    fn digest_is_sha256_hex() {
        let digest = content_digest("loctree");
        assert_eq!(digest.len(), 64);
        assert!(digest.chars().all(|ch| ch.is_ascii_hexdigit()));
    }
}
