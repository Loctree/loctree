//! Handler for `loct prune-old-artifacts` — local `.loctree/` housekeeping.
//!
//! Living-tree projects accumulate per-branch snapshot directories
//! (`<branch>@<commit>/snapshot.json`) under `.loctree/` over agent runs.
//! Stale sub-`.loctree/` directories from foreign envs or older runs can
//! shadow legitimate project roots (causing scope-drift bugs) and inflate
//! the repo. This command enumerates them, keeps the N newest per dir,
//! and offers a dry-run preview by default.

use std::cmp::Reverse;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use crate::cli::command::PruneOldArtifactsOptions;
use crate::fs_utils::SanitizedPath;

use super::super::DispatchResult;
use super::resource_limits::{
    MAX_SNAPSHOT_METADATA_PARSE_BYTES, SnapshotMetadataRead, read_snapshot_metadata_bounded,
};

const LOCTREE_DIR: &str = ".loctree";

#[derive(Debug)]
struct SnapshotDir {
    path: PathBuf,
    mtime: SystemTime,
    size_bytes: u64,
}

pub fn handle_prune_old_artifacts(opts: &PruneOldArtifactsOptions) -> DispatchResult {
    prune_with_remover(opts, remove_snapshot)
}

fn prune_with_remover(
    opts: &PruneOldArtifactsOptions,
    mut remove: impl FnMut(&Path, &SnapshotDir) -> io::Result<()>,
) -> DispatchResult {
    let root = opts.root.clone().map_or_else(std::env::current_dir, Ok);
    // Only the explicitly selected root may resolve through an alias.
    let root = match root.and_then(fs::canonicalize) {
        Ok(p) => p,
        Err(err) => {
            eprintln!("[loct][prune][error] cannot resolve project root: {err}");
            return DispatchResult::Exit(1);
        }
    };

    // Finish inventory before deleting anything. An unreadable subtree is an
    // incomplete plan, not an empty cache or a successful partial enumeration.
    let plans = match collect_plans(&root, opts.include_sub) {
        Ok(plans) => plans,
        Err(err) => {
            eprintln!("[loct][prune][error] incomplete inventory: {err}");
            return DispatchResult::Exit(1);
        }
    };
    if plans.is_empty() {
        println!(
            "[loct][prune] no `.loctree/` dirs found under {} — nothing to prune.",
            root.display()
        );
        return DispatchResult::Exit(0);
    }

    let mode = if opts.apply { "apply" } else { "dry-run" };
    println!(
        "[loct][prune] mode: {mode}, keep: {}, include-sub: {}",
        opts.keep, opts.include_sub
    );
    println!("[loct][prune] root: {}", root.display());
    println!();

    let mut total_removed_bytes: u64 = 0;
    let mut total_removed_dirs: usize = 0;
    let mut failed = false;
    for (loctree_dir, mut snapshot_dirs) in plans {
        if snapshot_dirs.len() <= opts.keep {
            println!(
                "  {} — {} snapshot(s), within keep threshold (skipped)",
                loctree_dir.display(),
                snapshot_dirs.len()
            );
            continue;
        }
        // Stable tie-breaking makes repeated dry-runs and apply agree.
        snapshot_dirs.sort_by(|a, b| {
            Reverse(a.mtime)
                .cmp(&Reverse(b.mtime))
                .then(a.path.cmp(&b.path))
        });
        let (keep, drop) = snapshot_dirs.split_at(opts.keep);
        println!(
            "  {} — {} snapshot(s), keep {} newest, prune {}:",
            loctree_dir.display(),
            snapshot_dirs.len(),
            keep.len(),
            drop.len()
        );
        for kept in keep {
            println!("    [keep] {}", kept.path.display());
        }
        for victim in drop {
            let label = if opts.apply { "drop" } else { "would-drop" };
            println!(
                "    [{label}] {} ({:.2} MB)",
                victim.path.display(),
                victim.size_bytes as f64 / 1_048_576.0
            );
            if opts.apply
                && let Err(err) = remove(&root, victim)
            {
                eprintln!(
                    "    [error] failed to remove {}: {err}",
                    victim.path.display()
                );
                failed = true;
                continue;
            }
            total_removed_bytes = total_removed_bytes.saturating_add(victim.size_bytes);
            total_removed_dirs += 1;
        }
    }
    println!();
    let action = if opts.apply {
        "removed"
    } else {
        "would remove"
    };
    println!(
        "[loct][prune] {action} {total_removed_dirs} snapshot dir(s), {:.2} MB",
        total_removed_bytes as f64 / 1_048_576.0
    );
    if failed {
        eprintln!(
            "[loct][prune][error] pruning incomplete; failed directories may be partially removed"
        );
    } else if !opts.apply && total_removed_dirs > 0 {
        println!("[loct][prune] re-run with `--apply` to actually delete.");
    }
    DispatchResult::Exit(i32::from(failed))
}

/// Reject every symlink component below the canonical selected root, then use
/// the shared containment witness. Canonical containment alone permits links.
/// This is a path-based recheck, not an atomic directory-handle capability:
/// concurrent renames between checks and filesystem calls remain a TOCTOU gap.
fn checked_prune_path(root: &Path, candidate: &Path) -> io::Result<SanitizedPath> {
    let relative = candidate.strip_prefix(root).map_err(|_| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "path escapes selected project",
        )
    })?;
    let mut path = root.to_path_buf();
    reject_link(&path)?;
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "ambiguous path component",
            ));
        };
        path.push(name);
        reject_link(&path)?;
    }
    let checked = SanitizedPath::within(root, candidate)?;
    if checked.as_path() != candidate {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "path changed during confinement check",
        ));
    }
    Ok(checked)
}

fn reject_link(path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if is_link(&meta) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("symlink/reparse point refused: {}", path.display()),
        ));
    }
    Ok(())
}

fn is_link(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // Refuse junctions and other reparse points as well as symbolic links.
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

fn checked_read_dir(root: &Path, dir: &Path) -> io::Result<fs::ReadDir> {
    let checked = checked_prune_path(root, dir)?;
    // Keep the stricter no-link check above, then use the shared I/O boundary
    // whose adjacent containment sanitizer is visible to the security guard.
    crate::fs_utils::read_dir_within(root, checked.as_path())
        .map_err(|err| io::Error::new(err.kind(), format!("{}: {err}", dir.display())))
}

/// Missing marker paths are normal; metadata failures are not. The parent has
/// already been checked by the caller. A discovered link is skipped entirely.
fn regular_metadata(root: &Path, path: &Path) -> io::Result<Option<fs::Metadata>> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing parent"))?;
    checked_prune_path(root, parent)?;
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    if is_link(&meta) {
        return Ok(None);
    }
    checked_prune_path(root, path)?;
    Ok(Some(meta))
}

type PrunePlan = Vec<(PathBuf, Vec<SnapshotDir>)>;

fn collect_plans(root: &Path, include_sub: bool) -> io::Result<PrunePlan> {
    // A file supplied as root must fail rather than claim an empty project.
    let checked = checked_prune_path(root, root)?;
    if !fs::symlink_metadata(checked.as_path())?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            "project root is not a directory",
        ));
    }
    let mut dirs = Vec::new();
    let candidate = root.join(LOCTREE_DIR);
    if regular_metadata(root, &candidate)?.is_some_and(|m| m.is_dir()) {
        dirs.push(candidate);
    }
    if include_sub {
        walk_for_loctree_dirs(root, root, &mut dirs)?;
    }
    dirs.sort();
    dirs.into_iter()
        .map(|dir| {
            let snapshots = collect_per_branch_snapshot_dirs(root, &dir)?;
            Ok((dir, snapshots))
        })
        .collect()
}

fn walk_for_loctree_dirs(
    root: &Path,
    dir: &Path,
    accumulator: &mut Vec<PathBuf>,
) -> io::Result<()> {
    for entry in checked_read_dir(root, dir)? {
        let path = entry?.path();
        let name = path.file_name().and_then(|n| n.to_str());
        if matches!(
            name,
            Some(".git" | "node_modules" | "target" | ".venv" | "dist" | "build" | ".loctree")
        ) {
            continue;
        }
        if !regular_metadata(root, &path)?.is_some_and(|m| m.is_dir()) {
            continue;
        }
        let candidate = path.join(LOCTREE_DIR);
        if regular_metadata(root, &candidate)?.is_some_and(|m| m.is_dir()) {
            accumulator.push(candidate);
        }
        walk_for_loctree_dirs(root, &path, accumulator)?;
    }
    Ok(())
}

fn collect_per_branch_snapshot_dirs(
    root: &Path,
    loctree_dir: &Path,
) -> io::Result<Vec<SnapshotDir>> {
    let mut out = Vec::new();
    for entry in checked_read_dir(root, loctree_dir)? {
        let path = entry?.path();
        if !regular_metadata(root, &path)?.is_some_and(|m| m.is_dir()) {
            continue;
        }
        let snapshot_file = path.join("snapshot.json");
        let Some(meta) = regular_metadata(root, &snapshot_file)?.filter(|m| m.is_file()) else {
            continue;
        };
        if !is_branch_snapshot(root, &path)? {
            continue;
        }
        out.push(SnapshotDir {
            mtime: meta.modified()?,
            size_bytes: directory_size(root, &path)?,
            path,
        });
    }
    Ok(out)
}

fn is_branch_snapshot(root: &Path, dir: &Path) -> io::Result<bool> {
    let Some(name) = dir.file_name().and_then(|n| n.to_str()) else {
        return Ok(false);
    };
    // `latest` mirrors a branch's artifacts and must not compete with it.
    if name == "latest" {
        return Ok(false);
    }
    if let Some((branch, commit)) = name.rsplit_once('@') {
        return Ok(!branch.is_empty()
            && !commit.is_empty()
            && commit.bytes().all(|b| b.is_ascii_hexdigit()));
    }
    // GitContext has historically emitted a branch-only segment when the
    // commit is unavailable. Require the snapshot's own identity for this
    // ambiguous legacy spelling; arbitrary marker files are not cache proof.
    let marker = checked_prune_path(root, &dir.join("snapshot.json"))?;
    match read_snapshot_metadata_bounded(marker.as_path(), MAX_SNAPSHOT_METADATA_PARSE_BYTES) {
        SnapshotMetadataRead::Parsed(meta) => Ok(meta.git_scan_id.as_deref() == Some(name)),
        SnapshotMetadataRead::Unreadable => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("cannot identify legacy snapshot: {}", dir.display()),
        )),
        SnapshotMetadataRead::OversizeSkipped { .. } => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "legacy snapshot identity exceeds metadata budget: {}",
                dir.display()
            ),
        )),
    }
}

fn directory_size(root: &Path, dir: &Path) -> io::Result<u64> {
    let mut total = 0u64;
    for entry in checked_read_dir(root, dir)? {
        let path = entry?.path();
        let Some(meta) = regular_metadata(root, &path)? else {
            continue;
        };
        if meta.is_dir() {
            total = total.saturating_add(directory_size(root, &path)?);
        } else if meta.is_file() {
            total = total.saturating_add(meta.len());
        }
    }
    Ok(total)
}

fn remove_snapshot(root: &Path, victim: &SnapshotDir) -> io::Result<()> {
    // Revalidate both cache ownership and all intermediate components at the
    // destructive boundary, not only when the preview/plan was collected.
    let parent = victim
        .path
        .parent()
        .filter(|p| p.file_name().is_some_and(|n| n == LOCTREE_DIR));
    if parent.is_none() || !is_branch_snapshot(root, &victim.path)? {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "target is not a per-branch snapshot",
        ));
    }
    let marker = victim.path.join("snapshot.json");
    if !regular_metadata(root, &marker)?.is_some_and(|m| m.is_file()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "snapshot marker changed",
        ));
    }
    let checked = checked_prune_path(root, &victim.path)?;
    fs::remove_dir_all(checked.as_path())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn make_snapshot_dir(parent: &Path, name: &str) -> PathBuf {
        let dir = parent.join(name);
        fs::create_dir_all(&dir).expect("owned prune fixture");
        fs::write(dir.join("snapshot.json"), b"{\"placeholder\": true}")
            .expect("owned prune fixture");
        dir
    }

    #[test]
    fn dry_run_does_not_delete() {
        let tmp = TempDir::new().expect("owned prune fixture");
        let loctree = tmp.path().join(".loctree");
        fs::create_dir_all(&loctree).expect("owned prune fixture");
        for branch in ["a@111", "b@222", "c@333", "d@444", "e@555"] {
            make_snapshot_dir(&loctree, branch);
        }
        let opts = PruneOldArtifactsOptions {
            root: Some(tmp.path().to_path_buf()),
            keep: 2,
            include_sub: false,
            apply: false,
        };
        assert!(matches!(
            handle_prune_old_artifacts(&opts),
            DispatchResult::Exit(0)
        ));
        // Dry-run: all five must still exist.
        assert_eq!(
            collect_per_branch_snapshot_dirs(
                &tmp.path().canonicalize().expect("owned prune fixture"),
                &loctree.canonicalize().expect("owned prune fixture")
            )
            .expect("owned prune fixture")
            .len(),
            5
        );
    }

    #[test]
    fn apply_keeps_newest_and_removes_rest() {
        let tmp = TempDir::new().expect("owned prune fixture");
        let loctree = tmp.path().join(".loctree");
        fs::create_dir_all(&loctree).expect("owned prune fixture");
        // Create dirs with deterministic mtimes: a oldest, e newest.
        for (i, branch) in ["a@111", "b@222", "c@333", "d@444", "e@555"]
            .iter()
            .enumerate()
        {
            let dir = make_snapshot_dir(&loctree, branch);
            let when =
                SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000 + i as u64);
            let snapshot = dir.join("snapshot.json");
            filetime_set(&snapshot, when).expect("deterministic snapshot mtime");
        }
        let opts = PruneOldArtifactsOptions {
            root: Some(tmp.path().to_path_buf()),
            keep: 2,
            include_sub: false,
            apply: true,
        };
        assert!(matches!(
            handle_prune_old_artifacts(&opts),
            DispatchResult::Exit(0)
        ));
        let remaining: Vec<String> = collect_per_branch_snapshot_dirs(
            &tmp.path().canonicalize().expect("owned prune fixture"),
            &loctree.canonicalize().expect("owned prune fixture"),
        )
        .expect("owned prune fixture")
        .into_iter()
        .map(|s| {
            s.path
                .file_name()
                .expect("owned prune fixture")
                .to_string_lossy()
                .into_owned()
        })
        .collect();
        assert_eq!(remaining.len(), 2);
        // Newest two (`d@444`, `e@555`) must survive.
        assert!(remaining.contains(&"d@444".to_string()));
        assert!(remaining.contains(&"e@555".to_string()));
    }

    #[test]
    fn partial_delete_failure_returns_failure_and_preserves_other_victim() {
        let tmp = TempDir::new().expect("owned fixture");
        let cache = tmp.path().join(".loctree");
        let first = make_snapshot_dir(&cache, "first@abc");
        let second = make_snapshot_dir(&cache, "second@def");
        let opts = PruneOldArtifactsOptions {
            root: Some(tmp.path().to_owned()),
            keep: 0,
            include_sub: false,
            apply: true,
        };
        let mut calls = 0;
        let result = prune_with_remover(&opts, |root, victim| {
            calls += 1;
            if calls == 1 {
                remove_snapshot(root, victim)
            } else {
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "injected owned deletion fault",
                ))
            }
        });
        assert!(matches!(result, DispatchResult::Exit(1)));
        assert_eq!(calls, 2);
        assert_eq!(
            usize::from(first.exists()) + usize::from(second.exists()),
            1
        );
    }

    #[test]
    fn sourcepathfail_rejects_escape_and_parent_components() {
        let tmp = TempDir::new().expect("owned fixture");
        let root = tmp.path().canonicalize().expect("canonical root");
        assert!(checked_prune_path(&root, root.parent().expect("parent")).is_err());
        assert!(checked_prune_path(&root, &root.join("..")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn sourcepathfail_rechecks_replaced_intermediate_cache_and_victim() {
        use std::os::unix::fs::symlink;
        for replaced in ["nested", "nested/.loctree", "nested/.loctree/old@abc"] {
            let tmp = TempDir::new().expect("owned fixture");
            let root = tmp.path().canonicalize().expect("canonical root");
            let outside = TempDir::new().expect("owned outside fixture");
            let outside = outside.path().canonicalize().expect("canonical outside");
            let victim = make_snapshot_dir(&root.join("nested/.loctree"), "old@abc");
            let plans = collect_plans(&root, true).expect("complete inventory");
            let snapshot = &plans[0].1[0];
            assert_eq!(snapshot.path, victim);
            let target = match replaced {
                "nested" => {
                    make_snapshot_dir(&outside.join(".loctree"), "old@abc");
                    outside.clone()
                }
                "nested/.loctree" => {
                    make_snapshot_dir(&outside, "old@abc");
                    outside.clone()
                }
                _ => make_snapshot_dir(&outside, "old@abc"),
            };
            let replaced_path = root.join(replaced);
            fs::rename(&replaced_path, root.join("parked")).expect("park owned original");
            symlink(&target, &replaced_path).expect("replace with outside alias");
            assert!(remove_snapshot(&root, snapshot).is_err(), "{replaced}");
            assert!(target.exists());
            assert!(
                target.join("snapshot.json").exists()
                    || target.join("old@abc/snapshot.json").exists()
                    || target.join(".loctree/old@abc/snapshot.json").exists()
            );
        }
    }

    fn filetime_set(path: &Path, when: SystemTime) -> std::io::Result<()> {
        // Touch via std: open + write empty preserves content, set_modified
        // updates mtime (Rust 1.75+).
        let file = fs::OpenOptions::new().write(true).open(path)?;
        file.set_modified(when)?;
        Ok(())
    }
}
