//! Retirement of pre-store snapshot payloads. The caller holds the global
//! store lock and its own project lock. Other project locks are nonblocking.
//! Inventory and deletion preflight finish before any payload is unlinked.
use std::io;
use std::path::Path;

use crate::config::CacheConfig;

pub(super) fn clean(
    root: &Path,
    namespace: &Path,
    policy: &CacheConfig,
    shared_payload_bytes: u64,
) -> io::Result<u64> {
    if !policy.auto_clean {
        return Ok(0);
    }
    #[cfg(unix)]
    {
        unix::clean(root, namespace, policy, shared_payload_bytes)
    }
    #[cfg(not(unix))]
    {
        let _ = (root, namespace, shared_payload_bytes);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "legacy cleanup needs stable physical file identity; payloads retained",
        ))
    }
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::collections::{BTreeMap, HashSet};
    use std::fs::{self, File, Metadata};
    use std::os::unix::fs::MetadataExt;
    use std::path::PathBuf;
    use std::time::{Duration, Instant, SystemTime};

    use fs4::fs_std::FileExt;

    use crate::snapshot::{
        SnapshotCacheLock, SnapshotCacheLockError, project_cache_dir,
        try_acquire_snapshot_cache_lock_for_bucket_id,
    };

    const MAX_ENTRIES: usize = 100_000;
    const DEADLINE: Duration = Duration::from_secs(2);
    const SNAPSHOT: &str = "snapshot.json";
    const VIEW: &str = "snapshot.view.json";
    const USED: &str = "snapshot.used";

    #[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
    struct FileId(u64, u64);

    fn identity(metadata: &Metadata) -> FileId {
        FileId(metadata.dev(), metadata.ino())
    }

    struct Budget {
        started: Instant,
        entries: usize,
    }

    impl Budget {
        fn new() -> Self {
            Self {
                started: Instant::now(),
                entries: 0,
            }
        }

        fn check(&mut self) -> io::Result<()> {
            self.entries += 1;
            if self.entries > MAX_ENTRIES || self.started.elapsed() > DEADLINE {
                return Err(io::Error::other(
                    "legacy cache inventory exceeded 100000 entries or 2 seconds; cleanup skipped",
                ));
            }
            Ok(())
        }
    }

    fn metadata(path: &Path, budget: &mut Budget) -> io::Result<Option<Metadata>> {
        budget.check()?;
        match fs::symlink_metadata(path) {
            Ok(metadata) => Ok(Some(metadata)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn entries(path: &Path, missing_ok: bool, budget: &mut Budget) -> io::Result<Vec<PathBuf>> {
        budget.check()?;
        let entries = match fs::read_dir(path) {
            Ok(entries) => entries,
            Err(error) if missing_ok && error.kind() == io::ErrorKind::NotFound => {
                return Ok(vec![]);
            }
            Err(error) => return Err(error),
        };
        let mut paths = Vec::new();
        for entry in entries {
            budget.check()?;
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() && !kind.is_symlink() {
                paths.push(entry.path());
            }
        }
        Ok(paths)
    }

    struct Bucket {
        path: PathBuf,
        blocked: bool,
        _lock: Option<SnapshotCacheLock>,
    }

    struct Alias {
        path: PathBuf,
        modified: SystemTime,
    }

    struct Payload {
        id: FileId,
        size: u64,
        links: u64,
        used: SystemTime,
        blocked: bool,
        shared: bool,
        aliases: Vec<Alias>,
    }

    fn inventory_alias(
        directory: &Path,
        blocked: bool,
        shared: &HashSet<FileId>,
        payloads: &mut BTreeMap<FileId, Payload>,
        budget: &mut Budget,
    ) -> io::Result<()> {
        if metadata(&directory.join(VIEW), budget)?.is_some() {
            return Ok(()); // The immutable store owns this view's lifecycle.
        }
        let path = directory.join(SNAPSHOT);
        let Some(info) = metadata(&path, budget)? else {
            return Ok(());
        };
        if !info.is_file() || info.file_type().is_symlink() {
            return Err(io::Error::other(
                "legacy snapshot is not a regular cache payload",
            ));
        }
        let modified = info.modified()?;
        let used = match metadata(&directory.join(USED), budget)? {
            Some(marker) if marker.is_file() && !marker.file_type().is_symlink() => {
                marker.modified()?.max(modified)
            }
            Some(_) => {
                return Err(io::Error::other(
                    "legacy usage marker is not a regular file",
                ));
            }
            None => modified,
        };
        let id = identity(&info);
        let payload = payloads.entry(id).or_insert_with(|| Payload {
            id,
            size: info.len(),
            links: info.nlink(),
            used,
            blocked,
            shared: shared.contains(&id),
            aliases: vec![],
        });
        payload.blocked |= blocked;
        payload.size = payload.size.max(info.len());
        payload.links = payload.links.max(info.nlink());
        payload.used = payload.used.max(used);
        payload.aliases.push(Alias { path, modified });
        Ok(())
    }

    pub(super) fn clean(
        root: &Path,
        namespace: &Path,
        policy: &CacheConfig,
        shared_payload_bytes: u64,
    ) -> io::Result<u64> {
        clean_with_budget(root, namespace, policy, shared_payload_bytes, Budget::new())
    }

    fn clean_with_budget(
        root: &Path,
        namespace: &Path,
        policy: &CacheConfig,
        shared_payload_bytes: u64,
        mut budget: Budget,
    ) -> io::Result<u64> {
        let max_size = crate::config::parse_cache_size(&policy.max_size)
            .ok_or_else(|| io::Error::other("invalid cache.max_size; legacy cleanup skipped"))?;
        let max_age = crate::config::parse_cache_age(&policy.older_than)
            .ok_or_else(|| io::Error::other("invalid cache.older_than; legacy cleanup skipped"))?;
        let current = project_cache_dir(root);
        let mut buckets = Vec::new();
        if current == namespace {
            buckets.push(Bucket {
                path: current.clone(),
                blocked: false,
                _lock: None,
            });
        } else {
            for path in entries(&namespace.join("projects"), true, &mut budget)? {
                let (blocked, lock) = if path == current {
                    (false, None)
                } else {
                    let id = path
                        .file_name()
                        .and_then(|id| id.to_str())
                        .ok_or_else(|| io::Error::other("invalid legacy project bucket name"))?;
                    match try_acquire_snapshot_cache_lock_for_bucket_id(id) {
                        Ok(lock) => (false, Some(lock)),
                        Err(SnapshotCacheLockError::Contended) => (true, None),
                        Err(error) => return Err(io::Error::other(error)),
                    }
                };
                buckets.push(Bucket {
                    path,
                    blocked,
                    _lock: lock,
                });
            }
        }
        // A crash before sidecar publication can leave a bare legacy-looking
        // alias to a shared object. Do not charge its inode a second time.
        let mut shared = HashSet::new();
        for directory in entries(&namespace.join("objects"), true, &mut budget)? {
            if !directory
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    name.len() == 64 && name.bytes().all(|byte| byte.is_ascii_hexdigit())
                })
            {
                continue;
            }
            if let Some(info) = metadata(&directory.join(SNAPSHOT), &mut budget)? {
                if !info.is_file() || info.file_type().is_symlink() {
                    return Err(io::Error::other("shared payload is not a regular file"));
                }
                shared.insert(identity(&info));
            }
        }
        let mut payloads = BTreeMap::new();
        for bucket in &buckets {
            inventory_alias(
                &bucket.path,
                bucket.blocked,
                &shared,
                &mut payloads,
                &mut budget,
            )?;
            for directory in entries(&bucket.path, false, &mut budget)? {
                // Unknown output directories remain user state. These are the
                // historical branch@sha layout and its stable latest alias.
                if !directory
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name == "latest" || name.contains('@'))
                {
                    continue;
                }
                inventory_alias(
                    &directory,
                    bucket.blocked,
                    &shared,
                    &mut payloads,
                    &mut budget,
                )?;
            }
        }
        let legacy_bytes = payloads
            .values()
            .filter(|payload| !payload.shared)
            .fold(0u64, |total, payload| total.saturating_add(payload.size));
        // The caller measures the complete namespace, including these legacy
        // inodes. Do not charge them again beside reports, views and hints.
        let mut total = shared_payload_bytes.max(legacy_bytes);
        let mut payloads: Vec<_> = payloads.into_values().collect();
        payloads.sort_by_key(|payload| payload.used);
        let mut retirement = Vec::new();
        let now = SystemTime::now();
        for payload in payloads {
            budget.check()?;
            let Ok(age) = now.duration_since(payload.used) else {
                continue;
            };
            if payload.blocked
                || payload.links > payload.aliases.len() as u64
                || (total <= max_size
                    && (age.as_secs() < policy.idle_grace_seconds || age.as_secs() < max_age))
            {
                continue;
            }
            let file = File::open(&payload.aliases[0].path)?;
            if !FileExt::try_lock_exclusive(&file)? {
                continue;
            }
            for alias in &payload.aliases {
                let info = metadata(&alias.path, &mut budget)?
                    .ok_or_else(|| io::Error::other("legacy snapshot changed during inventory"))?;
                if !info.is_file()
                    || info.file_type().is_symlink()
                    || identity(&info) != payload.id
                    || info.len() != payload.size
                    || info.modified()? != alias.modified
                    || metadata(&alias.path.with_file_name(VIEW), &mut budget)?.is_some()
                {
                    return Err(io::Error::other(
                        "legacy snapshot changed during inventory; cleanup skipped",
                    ));
                }
            }
            if !payload.shared {
                total = total.saturating_sub(payload.size);
            }
            retirement.push((payload, file));
        }
        budget.check()?; // No deletion occurred before complete inventory/preflight.
        let mut freed = 0u64;
        for (payload, _held) in retirement {
            for alias in &payload.aliases {
                fs::remove_file(&alias.path)?;
                let parent = alias
                    .path
                    .parent()
                    .ok_or_else(|| io::Error::other("legacy alias needs parent"))?;
                match fs::remove_file(parent.join(USED)) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
                // Remove only empty derived scan directories. Never remove a
                // bucket or recursively remove unknown artifacts/configuration.
                if !buckets.iter().any(|bucket| bucket.path == parent) {
                    match fs::remove_dir(parent) {
                        Ok(()) => {}
                        Err(error) if error.kind() == io::ErrorKind::DirectoryNotEmpty => {}
                        Err(error) => return Err(error),
                    }
                }
            }
            if !payload.shared {
                freed = freed.saturating_add(payload.size);
            }
        }
        Ok(freed)
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::snapshot::{acquire_snapshot_cache_lock, test_env::isolated_cache};

        fn policy() -> CacheConfig {
            CacheConfig {
                max_size: "0".into(),
                older_than: "0d".into(),
                idle_grace_seconds: 0,
                cleanup_interval_seconds: 0,
                ..Default::default()
            }
        }

        fn generation(bucket: &Path, name: &str) -> PathBuf {
            let directory = bucket.join(name);
            fs::create_dir_all(&directory).expect("generation");
            let path = directory.join(SNAPSHOT);
            fs::write(&path, b"complete legacy payload").expect("payload");
            path
        }

        #[test]
        fn legacy_hardlinks_count_once_and_unknown_files_survive() {
            let (cache, _guard) = isolated_cache();
            let root = tempfile::tempdir().expect("root");
            let bucket = project_cache_dir(root.path());
            let original = generation(&bucket, "main@1234");
            let size = fs::metadata(&original).expect("metadata").len();
            fs::hard_link(&original, bucket.join(SNAPSHOT)).expect("flat alias");
            fs::create_dir(bucket.join("latest")).expect("latest");
            fs::hard_link(&original, bucket.join("latest/snapshot.json")).expect("latest alias");
            fs::write(bucket.join("config.toml"), "preserve").expect("config");
            fs::write(original.with_file_name("user-output.txt"), "preserve").expect("output");
            let _project = acquire_snapshot_cache_lock(root.path()).expect("project lock");
            let _store = crate::snapshot::store::store_lock(root.path()).expect("store lock");
            assert_eq!(
                super::super::clean(root.path(), cache.path(), &policy(), 0).expect("cleanup"),
                size
            );
            assert!(!original.exists());
            assert!(!bucket.join(SNAPSHOT).exists());
            assert!(!bucket.join("latest").exists());
            assert!(bucket.join("config.toml").exists());
            assert!(original.with_file_name("user-output.txt").exists());
        }

        #[test]
        fn active_payload_and_contended_project_are_protected() {
            let (cache, _guard) = isolated_cache();
            let root = tempfile::tempdir().expect("root");
            let other = tempfile::tempdir().expect("other root");
            let active = generation(&project_cache_dir(root.path()), "main@active");
            let busy = generation(&project_cache_dir(other.path()), "main@busy");
            let reader = File::open(&active).expect("reader");
            FileExt::lock_shared(&reader).expect("reader lease");
            let _project = acquire_snapshot_cache_lock(root.path()).expect("project lock");
            let busy_lock = acquire_snapshot_cache_lock(other.path()).expect("busy project lock");
            let _store = crate::snapshot::store::store_lock(root.path()).expect("store lock");
            assert_eq!(
                super::super::clean(root.path(), cache.path(), &policy(), 0).expect("protected"),
                0
            );
            assert!(active.exists());
            assert!(busy.exists());
            // Match the production lease guard. A descriptor inherited by a
            // concurrently spawned process must not delay releasing the lock.
            FileExt::unlock(&reader).expect("release reader lease");
            drop(reader);
            drop(busy_lock);
            assert!(
                super::super::clean(root.path(), cache.path(), &policy(), 0).expect("released") > 0
            );
            assert!(!active.exists());
            assert!(!busy.exists());
        }

        #[test]
        fn grace_and_shared_budget_apply_without_double_counting() {
            let (cache, _guard) = isolated_cache();
            let root = tempfile::tempdir().expect("root");
            let path = generation(&project_cache_dir(root.path()), "main@old");
            let size = fs::metadata(&path).expect("size").len();
            let _project = acquire_snapshot_cache_lock(root.path()).expect("project lock");
            let _store = crate::snapshot::store::store_lock(root.path()).expect("store lock");
            let mut limit = policy();
            limit.idle_grace_seconds = 300;
            limit.max_size = size.to_string();
            assert_eq!(
                super::super::clean(root.path(), cache.path(), &limit, size).expect("grace"),
                0
            );
            limit.idle_grace_seconds = 0;
            limit.older_than = "7d".into();
            limit.max_size = size.to_string();
            assert_eq!(
                super::super::clean(root.path(), cache.path(), &limit, 0).expect("fits"),
                0
            );
            assert_eq!(
                super::super::clean(root.path(), cache.path(), &limit, size.saturating_add(1))
                    .expect("shared budget"),
                size
            );
            assert!(!path.exists());
        }

        #[test]
        fn incomplete_inventory_never_deletes_an_earlier_candidate() {
            let (cache, _guard) = isolated_cache();
            let root = tempfile::tempdir().expect("root");
            let bucket = project_cache_dir(root.path());
            let good = generation(&bucket, "main@good");
            let bad = bucket.join("main@bad");
            fs::create_dir(&bad).expect("directory");
            let outside = root.path().join("user-state.json");
            fs::write(&outside, b"preserve user state").expect("outside state");
            std::os::unix::fs::symlink(&outside, bad.join(SNAPSHOT)).expect("untrusted alias");
            let _project = acquire_snapshot_cache_lock(root.path()).expect("project lock");
            let _store = crate::snapshot::store::store_lock(root.path()).expect("store lock");
            assert!(super::super::clean(root.path(), cache.path(), &policy(), 0).is_err());
            assert!(good.exists(), "inventory must finish before any deletion");
            assert!(outside.exists(), "unknown user state preserved");
        }

        #[test]
        fn exhausted_preflight_budget_leaves_all_payloads_intact() {
            let (cache, _guard) = isolated_cache();
            let root = tempfile::tempdir().expect("root");
            let path = generation(&project_cache_dir(root.path()), "main@old");
            let _project = acquire_snapshot_cache_lock(root.path()).expect("project lock");
            let _store = crate::snapshot::store::store_lock(root.path()).expect("store lock");
            let budget = Budget {
                started: Instant::now(),
                entries: MAX_ENTRIES - 13,
            };
            assert!(clean_with_budget(root.path(), cache.path(), &policy(), 0, budget).is_err());
            assert!(path.exists(), "preflight refusal must not partially delete");
        }
    }
}
