//! Retire historical view/artifact bindings independently of payload leases.
//! The caller holds the store lock and its own project lock. Other project
//! locks are acquired without waiting and held through the complete preflight.
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use fs4::fs_std::FileExt;
use serde::Deserialize;

use crate::config::{CacheConfig, parse_cache_age, parse_cache_size};
use crate::snapshot::{
    Snapshot, SnapshotCacheLock, SnapshotCacheLockError, project_cache_dir,
    try_acquire_snapshot_cache_lock_for_bucket_id,
};

const MAX_HISTORY: usize = 1024;
const MAX_ENTRIES: usize = 100_000;
const DEADLINE: Duration = Duration::from_secs(2);
const VIEW: &str = "snapshot.view.json";
const SNAPSHOT: &str = "snapshot.json";

const OWNED: &[&str] = &[
    SNAPSHOT,
    VIEW,
    crate::snapshot_db::REUSE_FENCE_FILE,
    "snapshot.used",
    "analysis.json",
    "findings.json",
    "agent.json",
    "manifest.json",
    "report.sarif",
    "dead.json",
    "handlers.json",
    "circular.json",
    "py_races.json",
    "report.html",
];

#[cfg(unix)]
#[derive(Clone, Eq, Hash, PartialEq)]
struct FileId(u64, u64);
#[cfg(not(unix))]
#[derive(Clone, Eq, Hash, PartialEq)]
struct FileId(PathBuf);

#[cfg(unix)]
fn identity(_path: &Path, metadata: &fs::Metadata) -> (FileId, u64) {
    use std::os::unix::fs::MetadataExt;
    (FileId(metadata.dev(), metadata.ino()), metadata.nlink())
}

#[cfg(not(unix))]
fn identity(path: &Path, _metadata: &fs::Metadata) -> (FileId, u64) {
    (FileId(path.to_path_buf()), 1)
}

struct Budget {
    started: Instant,
    entries: usize,
}
impl Budget {
    fn check(&mut self) -> io::Result<()> {
        self.entries += 1;
        if self.entries > MAX_ENTRIES || self.started.elapsed() >= DEADLINE {
            return Err(io::Error::other(
                "historical view preflight exceeded 100000 entries or 2 seconds",
            ));
        }
        Ok(())
    }
}

fn metadata(path: &Path, budget: &mut Budget) -> io::Result<Option<fs::Metadata>> {
    budget.check()?;
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "historical view preflight refuses symlinks",
        )),
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn directories(path: &Path, budget: &mut Budget) -> io::Result<Vec<PathBuf>> {
    if metadata(path, budget)?.is_none() {
        return Ok(Vec::new());
    }
    let mut result = Vec::new();
    // List child directories of a local snapshot-cache bucket during prune.
    // nosemgrep: rust.actix.path-traversal.tainted-path.tainted-path
    for entry in fs::read_dir(path)? {
        budget.check()?;
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "historical view preflight refuses symlinks",
            ));
        }
        if kind.is_dir() {
            result.push(entry.path());
        }
    }
    Ok(result)
}

#[derive(Deserialize)]
struct ViewHeader {
    metadata: ViewMetadata,
}
#[derive(Deserialize)]
struct ViewMetadata {
    #[serde(default)]
    git_scan_id: Option<String>,
}

fn current_view(bucket: &Path, budget: &mut Budget) -> io::Result<Option<String>> {
    let path = bucket.join(VIEW);
    let Some(meta) = metadata(&path, budget)? else {
        return Ok(None);
    };
    if !meta.is_file() || meta.len() > 16 * 1024 * 1024 {
        return Err(io::Error::other("invalid current view metadata"));
    }
    let header: ViewHeader =
        // `path` is this bucket's current view file, joined locally from the cache layout.
        // nosemgrep: rust.actix.path-traversal.tainted-path.tainted-path
        serde_json::from_reader(fs::File::open(path)?).map_err(io::Error::other)?;
    Ok(header.metadata.git_scan_id)
}

struct OwnedFile {
    path: PathBuf,
    id: FileId,
    bytes: u64,
    links: u64,
}
struct HistoricalView {
    directory: PathBuf,
    modified: SystemTime,
    files: Vec<OwnedFile>,
    // Protect this exact binding inode through preflight and unlink. An
    // active baseline may share its payload with current yet need this view.
    _view_guard: fs::File,
}

pub(super) fn prune(
    root: &Path,
    namespace: &Path,
    policy: &CacheConfig,
    expire_by_age: bool,
) -> io::Result<usize> {
    prune_with_limit(root, namespace, policy, expire_by_age, MAX_HISTORY)
}

fn prune_with_limit(
    root: &Path,
    namespace: &Path,
    policy: &CacheConfig,
    expire_by_age: bool,
    history_limit: usize,
) -> io::Result<usize> {
    if !policy.auto_clean {
        return Ok(0);
    }
    let mut budget = Budget {
        started: Instant::now(),
        entries: 0,
    };
    let max_age = parse_cache_age(&policy.older_than)
        .ok_or_else(|| io::Error::other("invalid cache.older_than"))?;
    let max_size = parse_cache_size(&policy.max_size)
        .ok_or_else(|| io::Error::other("invalid cache.max_size"))?;
    let mut total = if expire_by_age {
        super::inventory::physical_size(namespace)?
    } else {
        0
    };
    budget.check()?;
    let own = project_cache_dir(root);
    let head = Snapshot::snapshot_path(root)
        .parent()
        .map(Path::to_path_buf);
    let relative_layout = own == namespace;
    let mut buckets = if relative_layout {
        vec![namespace.to_path_buf()]
    } else {
        directories(&namespace.join("projects"), &mut budget)?
    };
    buckets.sort();
    let mut held: Vec<SnapshotCacheLock> = Vec::new();
    let mut histories = Vec::new();
    for bucket in buckets {
        if bucket != own {
            let id = bucket
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| io::Error::other("invalid cache bucket"))?;
            match try_acquire_snapshot_cache_lock_for_bucket_id(id) {
                Ok(lock) => held.push(lock),
                Err(SnapshotCacheLockError::Contended) => continue,
                Err(error) => return Err(io::Error::other(error)),
            }
        }
        let current = current_view(&bucket, &mut budget)?;
        for directory in directories(&bucket, &mut budget)? {
            let name = directory.file_name().and_then(|name| name.to_str());
            if name == Some("latest")
                || name == current.as_deref()
                || head.as_ref() == Some(&directory)
            {
                continue;
            }
            let Some(view) = metadata(&directory.join(VIEW), &mut budget)? else {
                continue;
            };
            let Some(snapshot) = metadata(&directory.join(SNAPSHOT), &mut budget)? else {
                continue;
            };
            if !view.is_file() || !snapshot.is_file() {
                return Err(io::Error::other(
                    "historical view is not a regular cache binding",
                ));
            }
            let view_path = directory.join(VIEW);
            // Lease the historical view file under this cache bucket before unlink.
            // nosemgrep: rust.actix.path-traversal.tainted-path.tainted-path
            let view_guard = fs::File::open(&view_path)?;
            if !FileExt::try_lock_exclusive(&view_guard)? {
                continue; // Active views are an explicit history-cap exception.
            }
            if identity(&view_path, &view_guard.metadata()?).0 != identity(&view_path, &view).0 {
                return Err(io::Error::other(
                    "historical view changed while acquiring its lease",
                ));
            }
            let mut files = Vec::new();
            // Inventory owned files inside one historical cache view directory.
            // nosemgrep: rust.actix.path-traversal.tainted-path.tainted-path
            for entry in fs::read_dir(&directory)? {
                budget.check()?;
                let entry = entry?;
                let path = entry.path();
                let info = metadata(&path, &mut budget)?.ok_or_else(|| {
                    io::Error::other("historical artifact changed during preflight")
                })?;
                if info.is_file()
                    && entry
                        .file_name()
                        .to_str()
                        .is_some_and(|name| OWNED.contains(&name))
                {
                    let (id, links) = identity(&path, &info);
                    files.push(OwnedFile {
                        path,
                        id,
                        bytes: info.len(),
                        links,
                    });
                }
            }
            histories.push(HistoricalView {
                directory,
                modified: view.modified()?,
                files,
                _view_guard: view_guard,
            });
        }
    }
    histories.sort_by(|left, right| {
        left.modified
            .cmp(&right.modified)
            .then_with(|| left.directory.cmp(&right.directory))
    });
    let now = SystemTime::now();
    let mut retained = histories.len();
    let mut removed_links: HashMap<FileId, (u64, u64, u64)> = HashMap::new();
    let mut counted = HashSet::new();
    let mut victims = Vec::new();
    for history in histories {
        budget.check()?;
        let age = now
            .duration_since(history.modified)
            .unwrap_or_default()
            .as_secs();
        let aged = expire_by_age && age > max_age && age >= policy.idle_grace_seconds;
        if retained <= history_limit && !aged && (!expire_by_age || total <= max_size) {
            continue;
        }
        retained -= 1;
        for file in &history.files {
            let entry = removed_links
                .entry(file.id.clone())
                .or_insert((0, file.links, file.bytes));
            entry.0 += 1;
            if entry.0 >= entry.1 && counted.insert(file.id.clone()) {
                total = total.saturating_sub(entry.2);
            }
        }
        victims.push(history);
    }
    budget.check()?; // Complete inventory and selection precede the first unlink.
    let count = victims.len();
    for history in victims {
        for file in history.files {
            fs::remove_file(file.path)?;
        }
        match fs::remove_dir(&history.directory) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::DirectoryNotEmpty => {}
            Err(error) => return Err(error),
        }
    }
    drop(held);
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::test_env::isolated_cache;

    fn view(directory: &Path) {
        fs::create_dir_all(directory).expect("view directory");
        fs::write(directory.join(SNAPSHOT), "{}").expect("snapshot placeholder");
        fs::write(
            directory.join(VIEW),
            "{\"metadata\":{\"git_scan_id\":null}}",
        )
        .expect("view metadata");
    }

    #[test]
    fn current_latest_and_unknown_artifacts_survive_history_pruning() {
        let (cache, _guard) = isolated_cache();
        let project = tempfile::tempdir().expect("project");
        let bucket = project_cache_dir(project.path());
        fs::create_dir_all(&bucket).expect("bucket");
        fs::write(
            bucket.join(VIEW),
            "{\"metadata\":{\"git_scan_id\":\"current@12345678\"}}",
        )
        .expect("current binding");
        view(&bucket.join("current@12345678"));
        view(&bucket.join("latest"));
        let historical = bucket.join("old@12345678");
        view(&historical);
        fs::write(historical.join("notes.md"), "authored notes").expect("notes");
        assert_eq!(
            prune_with_limit(
                project.path(),
                cache.path(),
                &CacheConfig::default(),
                false,
                0
            )
            .expect("prune"),
            1
        );
        assert!(bucket.join("current@12345678").join(VIEW).exists());
        assert!(bucket.join("latest").join(VIEW).exists());
        assert!(bucket.join(VIEW).exists());
        assert!(!historical.join(VIEW).exists());
        assert_eq!(
            fs::read_to_string(historical.join("notes.md")).expect("notes preserved"),
            "authored notes"
        );
    }

    #[test]
    fn history_count_limit_retires_bindings_globally() {
        let (cache, _guard) = isolated_cache();
        let project = tempfile::tempdir().expect("project");
        let bucket = project_cache_dir(project.path());
        for name in ["a@12345678", "b@12345678", "c@12345678"] {
            view(&bucket.join(name));
        }
        assert_eq!(
            prune_with_limit(
                project.path(),
                cache.path(),
                &CacheConfig::default(),
                false,
                1
            )
            .expect("count prune"),
            2
        );
        let remaining = fs::read_dir(&bucket)
            .expect("bucket entries")
            .filter_map(Result::ok)
            .filter(|entry| entry.path().join(VIEW).exists())
            .count();
        assert_eq!(remaining, 1);
    }

    #[test]
    fn shared_active_payload_survives_history_alias_retirement() {
        let _legacy_json = crate::snapshot::test_env::legacy_json_publication();
        let (cache, _guard) = isolated_cache();
        let project = tempfile::tempdir().expect("project");
        let snapshot = Snapshot::new(vec![project.path().display().to_string()]);
        snapshot
            .save(project.path())
            .expect("publish active snapshot");
        let bucket = project_cache_dir(project.path());
        let historical = bucket.join("old@12345678");
        fs::create_dir(&historical).expect("history directory");
        fs::hard_link(
            Snapshot::snapshot_path(project.path()),
            historical.join(SNAPSHOT),
        )
        .expect("shared history alias");
        fs::write(
            historical.join(VIEW),
            "{\"metadata\":{\"git_scan_id\":null}}",
        )
        .expect("view");
        fs::write(historical.join("report.html"), [1_u8; 1024]).expect("historical report");
        let pressure = CacheConfig {
            max_size: "0".into(),
            ..Default::default()
        };
        assert_eq!(
            prune_with_limit(project.path(), cache.path(), &pressure, true, MAX_HISTORY)
                .expect("prune alias"),
            1
        );
        assert!(Snapshot::snapshot_path(project.path()).exists());
        assert!(
            Snapshot::load(project.path()).is_ok(),
            "active payload and current view remain readable"
        );
        assert!(!historical.exists());
    }

    #[test]
    fn active_historical_view_survives_until_its_generation_lease_is_dropped() {
        let _legacy_json = crate::snapshot::test_env::legacy_json_publication();
        let (cache, _guard) = isolated_cache();
        let project = tempfile::tempdir().expect("project");
        let old = Snapshot::new(vec![project.path().display().to_string()]);
        old.save(project.path()).expect("publish old generation");
        let current_path = Snapshot::snapshot_path(project.path());
        let historical = project_cache_dir(project.path()).join("old@12345678");
        fs::create_dir(&historical).expect("history directory");
        fs::hard_link(&current_path, historical.join(SNAPSHOT)).expect("history payload alias");
        fs::hard_link(current_path.with_file_name(VIEW), historical.join(VIEW))
            .expect("history generation view alias");
        let current = Snapshot::new(vec![project.path().display().to_string()]);
        current
            .save(project.path())
            .expect("publish same payload with a new current binding");
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let live = current_path.with_file_name(VIEW);
            let historical_view = historical.join(VIEW);
            let live_meta = fs::metadata(&live).expect("live view metadata");
            let old_meta = fs::metadata(&historical_view).expect("historical view metadata");
            assert_ne!(
                (live_meta.dev(), live_meta.ino()),
                (old_meta.dev(), old_meta.ino()),
                "republish must leave the leased historical view on its own inode"
            );
        }
        assert_eq!(
            fs::read_dir(cache.path().join("objects"))
                .expect("objects")
                .filter_map(Result::ok)
                .filter(|entry| entry.path().is_dir())
                .count(),
            1,
            "both generations share one payload"
        );
        assert_eq!(
            prune_with_limit(
                project.path(),
                cache.path(),
                &CacheConfig::default(),
                false,
                0
            )
            .expect("active-view prune"),
            0
        );
        assert!(
            historical.join(VIEW).exists(),
            "an active old generation keeps its exact view"
        );
        drop(old);
        assert_eq!(
            prune_with_limit(
                project.path(),
                cache.path(),
                &CacheConfig::default(),
                false,
                0
            )
            .expect("released-view prune"),
            1
        );
        assert!(!historical.exists());
        assert!(current_path.exists());
        assert!(
            Snapshot::load(project.path()).is_ok(),
            "current binding and shared payload stay live"
        );
        drop(current);
    }
}
