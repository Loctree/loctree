//! Bounded cache footprint inventory. Hardlinked aliases consume one payload;
//! metadata and other generated artifacts still count against the same budget.
use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::Path;
#[cfg(not(unix))]
use std::path::PathBuf;
use std::time::{Duration, Instant};

const MAX_ENTRIES: usize = 100_000;
const DEADLINE: Duration = Duration::from_secs(2);

#[cfg(unix)]
type FileIdentity = (u64, u64);
#[cfg(not(unix))]
type FileIdentity = PathBuf;

#[cfg(unix)]
fn identity(_path: &Path, metadata: &fs::Metadata) -> FileIdentity {
    use std::os::unix::fs::MetadataExt;
    (metadata.dev(), metadata.ino())
}

#[cfg(not(unix))]
fn identity(path: &Path, _metadata: &fs::Metadata) -> FileIdentity {
    path.to_path_buf()
}

fn check_budget(entries: usize, started: Instant) -> io::Result<()> {
    if entries > MAX_ENTRIES || started.elapsed() >= DEADLINE {
        return Err(io::Error::other(
            "cache footprint inventory budget exceeded",
        ));
    }
    Ok(())
}

/// Count unique regular-file bytes without opening payload contents. Any
/// symlink, traversal error or incomplete inventory rejects the measurement;
/// callers must never make eviction decisions from a partial total.
pub(super) fn physical_size(namespace: &Path) -> io::Result<u64> {
    let started = Instant::now();
    let metadata = fs::symlink_metadata(namespace)?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "cache namespace must be a directory without a symlink root",
        ));
    }
    let root = namespace.canonicalize()?;
    let mut pending = vec![root.clone()];
    let mut seen = HashSet::new();
    let mut entries = 0usize;
    let mut bytes = 0u64;
    while let Some(directory) = pending.pop() {
        check_budget(entries, started)?;
        let current = fs::symlink_metadata(&directory)?;
        if current.file_type().is_symlink() || !directory.canonicalize()?.starts_with(&root) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "cache inventory encountered a symlink or path escape",
            ));
        }
        for entry in fs::read_dir(&directory)? {
            entries += 1;
            check_budget(entries, started)?;
            let entry = entry?;
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path)?;
            if metadata.file_type().is_symlink() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "cache inventory refuses symlinks",
                ));
            }
            if metadata.is_dir() {
                pending.push(path);
            } else if metadata.is_file() && seen.insert(identity(&path, &metadata)) {
                bytes = bytes
                    .checked_add(metadata.len())
                    .ok_or_else(|| io::Error::other("cache footprint size overflow"))?;
            }
        }
    }
    check_budget(entries, started)?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn footprint_includes_payload_views_and_metadata_once() {
        let cache = tempfile::tempdir().expect("cache");
        fs::create_dir(cache.path().join("objects")).expect("objects");
        fs::write(cache.path().join("objects/snapshot.json"), [1_u8; 100]).expect("payload");
        fs::write(cache.path().join("snapshot.view.json"), [2_u8; 17]).expect("view");
        fs::write(cache.path().join("metadata"), [3_u8; 8]).expect("metadata");
        #[cfg(unix)]
        fs::hard_link(
            cache.path().join("objects/snapshot.json"),
            cache.path().join("snapshot.json"),
        )
        .expect("alias");
        assert_eq!(
            physical_size(cache.path()).expect("complete footprint"),
            125
        );
    }

    #[test]
    fn missing_or_non_directory_namespace_fails_closed() {
        let cache = tempfile::tempdir().expect("cache");
        assert!(physical_size(&cache.path().join("missing")).is_err());
        let file = cache.path().join("file");
        fs::write(&file, "content").expect("file");
        assert!(physical_size(&file).is_err());
    }

    #[test]
    #[cfg(unix)]
    fn symlink_escape_and_symlink_root_fail_closed() {
        let cache = tempfile::tempdir().expect("cache");
        let outside = tempfile::tempdir().expect("outside");
        fs::write(outside.path().join("payload"), [1_u8; 32]).expect("external payload");
        std::os::unix::fs::symlink(outside.path(), cache.path().join("escape")).expect("symlink");
        assert!(physical_size(cache.path()).is_err());
        assert!(physical_size(&cache.path().join("escape")).is_err());
    }
}
