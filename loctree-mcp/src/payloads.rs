//! Out-of-tree MCP payload spill.
//!
//! Full tool payloads are written by digest under
//! `checkout_dir(root)/mcp-payloads` with owner-only permissions. Nothing in
//! this module creates `<project>/.loctree/mcp-response-payloads/`.
//!
//! Vibecrafted with AI Agents by Vetcoders (c)2024-2026 LibraxisAI

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;

/// Directory name under the checkout bucket.
pub(crate) const PAYLOAD_DIR_NAME: &str = "mcp-payloads";

// Keep the old cleanup contract exercised, but never link a checkout
// deletion path into the read-only server.
#[cfg(test)]
/// In-repo directory written by 0.15 MCP builds.
pub(crate) const LEGACY_DIR_NAME: &str = "mcp-response-payloads";

/// Best-effort lifetime of a spilled payload.
pub(crate) const PAYLOAD_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Hourly GC cadence.
pub(crate) const GC_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// SHA-256 hex of a payload body. The digest is the filename identity, so
/// identical payloads reuse one file.
pub(crate) fn sha256_hex(body: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(body.as_bytes());
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Reduce a tool name to a filename-safe stem.
pub(crate) fn sanitize_artifact_stem(value: &str) -> String {
    let sanitized: String = value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '-'
            }
        })
        .collect();
    if sanitized.is_empty() {
        "tool".to_string()
    } else {
        sanitized
    }
}

fn payload_dir_for(project: Option<&Path>) -> PathBuf {
    match project {
        Some(project) => loctree::snapshot_db::checkout_dir(project).join(PAYLOAD_DIR_NAME),
        None => loctree::snapshot::cache_base_dir().join(PAYLOAD_DIR_NAME),
    }
}

fn plain_directory(path: &Path) -> bool {
    path.symlink_metadata()
        .is_ok_and(|meta| meta.is_dir() && !is_link(&meta))
}

fn is_link(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    meta.is_symlink()
}

/// Write `raw` atomically and return the final path.
///
/// The file mode is `0600` on Unix. A payload that is already present with
/// the same digest is left in place.
pub(crate) fn write_full_tool_payload(
    tool: &str,
    project: Option<&Path>,
    raw: &str,
) -> io::Result<PathBuf> {
    write_payload(tool, project, raw, "full.json")
}

pub(crate) fn write_locations(project: &Path, raw: &str) -> io::Result<PathBuf> {
    write_payload("find", Some(project), raw, "locations.txt")
}

fn write_payload(
    tool: &str,
    project: Option<&Path>,
    raw: &str,
    suffix: &str,
) -> io::Result<PathBuf> {
    let dir = payload_dir_for(project);
    // Check each bucket before creating anything below it or changing its mode.
    let levels = if project.is_some() { 4 } else { 2 };
    let components: Vec<_> = dir.ancestors().take(levels).collect();
    for component in components.into_iter().rev() {
        fs::create_dir_all(component)?;
        if !plain_directory(component) {
            return Err(io::Error::other("unsafe payload directory"));
        }
    }
    owner_only_dir(&dir)?;

    let digest = sha256_hex(raw);
    let file_name = format!("{}-{digest}.{suffix}", sanitize_artifact_stem(tool));
    let final_path = dir.join(file_name);
    let published = || {
        final_path
            .symlink_metadata()
            .is_ok_and(|meta| meta.is_file() && !is_link(&meta))
    };
    if published() {
        return Ok(final_path);
    }

    let mut file = NamedTempFile::new_in(&dir)?;
    owner_only_file(file.as_file())?;
    file.write_all(raw.as_bytes())?;
    file.as_file().sync_all()?;
    if let Err(error) = file.persist_noclobber(&final_path) {
        // Another writer may have published this digest since our first check.
        if error.error.kind() == io::ErrorKind::AlreadyExists && published() {
            return Ok(final_path);
        }
        return Err(error.error);
    }
    // Serving a read must never remove legacy payloads in the project.
    Ok(final_path)
}

#[cfg(unix)]
fn owner_only_file(file: &fs::File) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut permissions = file.metadata()?.permissions();
    permissions.set_mode(0o600);
    file.set_permissions(permissions)
}

#[cfg(not(unix))]
fn owner_only_file(_file: &fs::File) -> io::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn owner_only_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut permissions = fs::metadata(dir)?.permissions();
    permissions.set_mode(0o700);
    fs::set_permissions(dir, permissions)
}

#[cfg(not(unix))]
fn owner_only_dir(_dir: &Path) -> io::Result<()> {
    Ok(())
}

/// True when `name` matches the shared legacy and current payload format: `{tool}-{64 hex}.full.json`.
pub(crate) fn is_payload_name(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".full.json") else {
        return false;
    };
    let Some((tool, digest)) = stem.rsplit_once('-') else {
        return false;
    };
    !tool.is_empty()
        && tool
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
        && digest.len() == 64
        && digest.chars().all(|ch| ch.is_ascii_hexdigit())
}

/// Remove `<project>/.loctree/mcp-response-payloads/` only when every entry
/// is a known 0.15 payload filename. A foreign file keeps the directory.
#[cfg(unix)]
#[cfg(test)]
fn clean_legacy_payload_dir(project: &Path) -> io::Result<bool> {
    use rustix::fs::{AtFlags, Dir, Mode, OFlags, open, openat, unlinkat};
    use rustix::io::Errno;

    // Resolve one fixed child at a time. Keep the handles for enumeration and
    // deletion so a later symlink swap cannot redirect either operation.
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let dirs = (|| {
        let root = open(project, flags, Mode::empty())?;
        let parent = openat(root, ".loctree", flags, Mode::empty())?;
        let dir = openat(&parent, LEGACY_DIR_NAME, flags, Mode::empty())?;
        Ok((parent, dir))
    })();
    let (parent, dir) = match dirs {
        Ok(dirs) => dirs,
        Err(Errno::NOENT | Errno::NOTDIR | Errno::LOOP | Errno::MLINK) => return Ok(false),
        Err(error) => return Err(error.into()),
    };

    let mut names = Vec::new();
    for entry in Dir::read_from(&dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        if !entry.file_type().is_file() || !name.to_str().is_ok_and(is_payload_name) {
            return Ok(false);
        }
        names.push(name.to_owned());
    }
    for name in names {
        unlinkat(&dir, name, AtFlags::empty())?;
    }
    unlinkat(parent, LEGACY_DIR_NAME, AtFlags::REMOVEDIR)?;
    Ok(true)
}

#[cfg(not(unix))]
#[cfg(test)]
fn clean_legacy_payload_dir(project: &Path) -> io::Result<bool> {
    if !plain_directory(project) {
        return Ok(false);
    }
    let root = project.canonicalize()?;
    let parent = root.join(".loctree");
    let dir = parent.join(LEGACY_DIR_NAME);
    let confined = || {
        [&parent, &dir]
            .into_iter()
            .all(|path| confined_directory(path))
    };
    if !confined() {
        return Ok(false);
    }
    // Fixed <project>/.loctree/<const> directory, verified non-symlink and canonical by confined().
    // nosemgrep: rust.actix.path-traversal.tainted-path.tainted-path
    let entries = fs::read_dir(&dir)?.collect::<Result<Vec<_>, _>>()?;
    let known = entries.iter().all(|entry| {
        entry
            .path()
            .symlink_metadata()
            .is_ok_and(|meta| meta.is_file() && !is_link(&meta))
            && entry.file_name().to_str().is_some_and(is_payload_name)
    });
    if !known {
        return Ok(false);
    }
    for entry in &entries {
        if !confined() {
            return Ok(false);
        }
        fs::remove_file(entry.path())?;
    }
    if !confined() {
        return Ok(false);
    }
    fs::remove_dir(&dir)?;
    Ok(true)
}

fn is_cache_payload(name: &str) -> bool {
    is_payload_name(name)
        || name
            .strip_prefix("find-")
            .and_then(|s| s.strip_suffix(".locations.txt"))
            .is_some_and(|s| s.len() == 64 && s.bytes().all(|c| c.is_ascii_hexdigit()))
}

/// GC every checkout payload bucket plus the no-project cache bucket.
pub(crate) fn gc_all_payloads() {
    gc_payloads_in(&loctree::snapshot::cache_base_dir(), SystemTime::now());
}

fn expired(meta: &fs::Metadata, now: SystemTime) -> bool {
    meta.is_file()
        && !is_link(meta)
        && meta.modified().is_ok_and(|modified| {
            now.duration_since(modified)
                .is_ok_and(|age| age > PAYLOAD_TTL)
        })
}

#[cfg(unix)]
fn gc_payloads_in(cache: &Path, now: SystemTime) {
    use rustix::fd::OwnedFd;
    use rustix::fs::{AtFlags, Dir, Mode, OFlags, open, openat, unlinkat};

    // Pin each directory just like legacy cleanup. Never re-resolve a path
    // obtained from enumeration when inspecting or removing a file.
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let collect = |bucket: &OwnedFd| {
        let Ok(dir) = openat(bucket, PAYLOAD_DIR_NAME, flags, Mode::empty()) else {
            return;
        };
        let Ok(entries) = Dir::read_from(&dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if !entry.file_type().is_file() || !name.to_str().is_ok_and(is_cache_payload) {
                continue;
            }
            let read = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
            let Ok(fd) = openat(&dir, name, read, Mode::empty()) else {
                continue;
            };
            if fs::File::from(fd)
                .metadata()
                .is_ok_and(|meta| expired(&meta, now))
            {
                let _ = unlinkat(&dir, name, AtFlags::empty());
            }
        }
    };
    let Ok(root) = open(cache, flags, Mode::empty()) else {
        return;
    };
    collect(&root);
    let Ok(checkouts) = openat(
        root,
        loctree::snapshot_db::CHECKOUTS_DIR,
        flags,
        Mode::empty(),
    ) else {
        return;
    };
    let Ok(entries) = Dir::read_from(&checkouts) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if entry.file_type().is_dir()
            && !matches!(name.to_bytes(), b"." | b"..")
            && let Ok(bucket) = openat(&checkouts, name, flags, Mode::empty())
        {
            collect(&bucket);
        }
    }
}

#[cfg(not(unix))]
fn confined_directory(path: &Path) -> bool {
    plain_directory(path) && path.canonicalize().is_ok_and(|resolved| resolved == path)
}

#[cfg(not(unix))]
fn gc_payloads_in(cache: &Path, now: SystemTime) {
    if !plain_directory(cache) {
        return;
    }
    let Ok(root) = cache.canonicalize() else {
        return;
    };
    let collect = |bucket: &Path| {
        let dir = bucket.join(PAYLOAD_DIR_NAME);
        let confined = || {
            dir.starts_with(&root)
                && confined_directory(&root)
                && dir
                    .ancestors()
                    .take_while(|p| *p != root)
                    .all(confined_directory)
        };
        if !confined() {
            return;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if entry.file_name().to_str().is_some_and(is_cache_payload)
                && path
                    .symlink_metadata()
                    .is_ok_and(|meta| expired(&meta, now))
                && confined()
            {
                let _ = fs::remove_file(path);
            }
        }
    };
    collect(&root);
    let checkouts = root.join(loctree::snapshot_db::CHECKOUTS_DIR);
    if !confined_directory(&checkouts) {
        return;
    }
    let Ok(entries) = fs::read_dir(checkouts) else {
        return;
    };
    for entry in entries.flatten() {
        if confined_directory(&entry.path()) {
            collect(&entry.path());
        }
    }
}

/// Startup GC, then an hourly best-effort pass. Failures are ignored.
pub(crate) fn spawn_payload_gc() {
    tokio::spawn(async {
        loop {
            let _ = tokio::task::spawn_blocking(gc_all_payloads).await;
            tokio::time::sleep(GC_INTERVAL).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_name_accepts_only_the_0_15_shape() {
        assert!(is_payload_name(
            "slice-0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef.full.json"
        ));
        assert!(!is_payload_name("notes.txt"));
        assert!(!is_payload_name("slice-abcd.full.json"));
        assert!(!is_payload_name(
            "slice-0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef.full.json.bak"
        ));
    }

    #[test]
    fn legacy_dir_is_removed_only_when_every_entry_matches() {
        let temp = tempfile::tempdir().expect("temp");
        let dir = temp.path().join(".loctree").join(LEGACY_DIR_NAME);
        fs::create_dir_all(&dir).expect("mkdir");
        let good =
            "find-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.full.json";
        fs::write(dir.join(good), "{}").expect("write good");
        fs::write(dir.join("keep-me.txt"), "foreign").expect("write foreign");
        assert!(!clean_legacy_payload_dir(temp.path()).expect("clean"));
        assert!(dir.join("keep-me.txt").is_file(), "foreign file must stay");

        fs::remove_file(dir.join("keep-me.txt")).expect("drop foreign");
        assert!(clean_legacy_payload_dir(temp.path()).expect("clean known"));
        assert!(!dir.exists(), "known legacy directory is removed");
    }

    #[cfg(unix)]
    #[test]
    fn legacy_cleanup_refuses_symlinked_components() {
        use std::os::unix::fs::symlink;

        for link_parent in [true, false] {
            let project = tempfile::tempdir().unwrap();
            let outside = tempfile::tempdir().unwrap();
            let parent = project.path().join(".loctree");
            let target = outside.path().join(LEGACY_DIR_NAME);
            fs::create_dir(&target).unwrap();
            let file = target.join(format!("find-{}.full.json", sha256_hex("{}")));
            fs::write(&file, "untouched").unwrap();
            if link_parent {
                symlink(outside.path(), &parent).unwrap();
            } else {
                fs::create_dir(&parent).unwrap();
                symlink(&target, parent.join(LEGACY_DIR_NAME)).unwrap();
            }

            let result = clean_legacy_payload_dir(project.path());
            assert_eq!(fs::read(&file).unwrap(), b"untouched");
            assert!(!result.unwrap());
        }
    }

    #[test]
    fn spill_lands_outside_the_repo_and_is_owner_only() {
        let temp = tempfile::tempdir().expect("temp");
        let path =
            write_full_tool_payload("slice", Some(temp.path()), "{\"ok\":true}").expect("spill");
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        assert!(
            name.ends_with(".full.json"),
            "payload filename {name} must keep the 0.15 suffix"
        );
        assert!(
            !path.starts_with(temp.path().join(".loctree")),
            "payload must not land in the project tree: {}",
            path.display()
        );
        assert_eq!(fs::read_to_string(&path).expect("read"), "{\"ok\":true}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).expect("meta").permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "payload mode {mode:o}");
        }
        let again =
            write_full_tool_payload("slice", Some(temp.path()), "{\"ok\":true}").expect("reuse");
        assert_eq!(path, again, "identical digest reuses the file");
    }

    #[test]
    fn concurrent_spills_reuse_one_complete_payload() {
        const WRITERS: usize = 8;
        let project = tempfile::tempdir().unwrap();
        let dir = payload_dir_for(Some(project.path()));
        fs::create_dir_all(&dir).unwrap();
        let raw = format!(r#"{{"data":"{}"}}"#, "x".repeat(128 * 1024));
        let name = format!("slice-{}.full.json", sha256_hex(&raw));
        let expected = dir.join(&name);
        let occupied = dir.join(format!(".{name}.{}.tmp", std::process::id()));
        fs::write(&occupied, "other writer").unwrap();

        let start = std::sync::Barrier::new(WRITERS);
        std::thread::scope(|scope| {
            let writers: Vec<_> = (0..WRITERS)
                .map(|_| {
                    scope.spawn(|| {
                        start.wait();
                        write_full_tool_payload("slice", Some(project.path()), &raw)
                    })
                })
                .collect();
            for writer in writers {
                assert_eq!(writer.join().unwrap().unwrap(), expected);
            }
        });

        assert_eq!(fs::read_to_string(&expected).unwrap(), raw);
        assert_eq!(fs::read(&occupied).unwrap(), b"other writer");
        fs::remove_file(occupied).unwrap();
        fs::remove_file(expected).unwrap();
        fs::remove_dir(dir).expect("no temporary files left behind");
    }

    #[cfg(unix)]
    #[test]
    fn spill_rejects_symlink_at_digest_path() {
        let project = tempfile::tempdir().unwrap();
        let dir = payload_dir_for(Some(project.path()));
        fs::create_dir_all(&dir).unwrap();
        let target = project.path().join("unrelated");
        fs::write(&target, "untouched").unwrap();
        let path = dir.join(format!("slice-{}.full.json", sha256_hex("{}")));
        std::os::unix::fs::symlink(&target, &path).unwrap();

        assert!(write_full_tool_payload("slice", Some(project.path()), "{}").is_err());
        assert!(path.is_symlink());
        assert_eq!(fs::read(target).unwrap(), b"untouched");
        fs::remove_file(path).unwrap();
        fs::remove_dir(dir).expect("failed publication left no temporary files");
    }

    #[cfg(unix)]
    #[test]
    fn spill_refuses_linked_payload_directory() {
        let project = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let dir = payload_dir_for(Some(project.path()));
        fs::create_dir_all(dir.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(outside.path(), &dir).unwrap();
        let result = write_full_tool_payload("slice", Some(project.path()), "{}");
        fs::remove_file(dir).unwrap();
        assert!(result.is_err());
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
    }

    #[test]
    fn gc_drops_only_expired_payloads() {
        let temp = tempfile::tempdir().unwrap();
        for bucket in [
            temp.path().to_owned(),
            temp.path().join("checkouts/0123456789abcdef"),
        ] {
            let dir = bucket.join(PAYLOAD_DIR_NAME);
            fs::create_dir_all(&dir).unwrap();
            let fresh = dir.join(format!("slice-{}.full.json", sha256_hex("new")));
            let stale = dir.join(format!("tool-name-{}.full.json", sha256_hex("old")));
            let foreign = dir.join("stale.full.json");
            let past = SystemTime::now() - PAYLOAD_TTL * 2;
            fs::write(&fresh, "new").unwrap();
            for path in [&stale, &foreign] {
                fs::write(path, "old").unwrap();
                filetime_set(path, past);
            }
            gc_payloads_in(temp.path(), SystemTime::now());
            assert!(!stale.exists());
            assert!(fresh.is_file());
            assert!(foreign.is_file());
        }
    }

    #[cfg(unix)]
    #[test]
    fn gc_refuses_symlinked_cache_components_and_files() {
        use std::os::unix::fs::symlink;
        let checkout = "checkouts/0123456789abcdef";
        for (link, tail) in [
            ("cache", "mcp-payloads"),
            ("cache/mcp-payloads", ""),
            ("cache/checkouts", "0123456789abcdef/mcp-payloads"),
            ("cache/checkouts/0123456789abcdef", "mcp-payloads"),
            ("cache/checkouts/0123456789abcdef/mcp-payloads", ""),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let outside = tempfile::tempdir().unwrap();
            let link = temp.path().join(link);
            fs::create_dir_all(link.parent().unwrap()).unwrap();
            symlink(outside.path(), &link).unwrap();
            let dir = outside.path().join(tail);
            fs::create_dir_all(&dir).unwrap();
            let file = dir.join(format!("find-{}.full.json", sha256_hex("{}")));
            fs::write(&file, "untouched").unwrap();
            gc_payloads_in(
                &temp.path().join("cache"),
                SystemTime::now() + PAYLOAD_TTL * 2,
            );
            assert!(file.exists(), "followed {}", link.display());
        }
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join(checkout).join(PAYLOAD_DIR_NAME);
        fs::create_dir_all(&dir).unwrap();
        let link = dir.join(format!("find-{}.full.json", sha256_hex("{}")));
        let target = temp.path().join("foreign");
        fs::write(&target, "untouched").unwrap();
        symlink(&target, &link).unwrap();
        gc_payloads_in(temp.path(), SystemTime::now() + PAYLOAD_TTL * 2);
        assert!(link.is_symlink());
    }

    fn filetime_set(path: &Path, when: SystemTime) {
        let file = fs::File::options().write(true).open(path).expect("open");
        let times = fs::FileTimes::new().set_modified(when);
        file.set_times(times).expect("set mtime");
    }
}
