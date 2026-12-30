//! `loct info` — report the snapshot the common freshness authority acquired.
//!
//! Info is not a second scanner. It calls the same `acquire_snapshot` path as
//! other read commands, then prints metadata, the detected stack, and a graph
//! summary. `--no-scan` / `--fail-stale` / `--fresh` keep their existing
//! meanings, including the read-only conflict.

use std::io;
use std::path::{Path, PathBuf};

use serde::Serialize;

use super::super::super::command::{GlobalOptions, InfoOptions};
use super::super::DispatchResult;

#[derive(Debug, Serialize, PartialEq, Eq)]
struct InfoMetadata {
    schema_version: String,
    analysis_generation: String,
    generated_at: String,
    roots: Vec<String>,
    languages: Vec<String>,
    file_count: usize,
    total_loc: usize,
    scan_duration_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    git_repo: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    git_owner_repo: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    git_branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    git_commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    git_scan_id: Option<String>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
struct InfoAnalysis {
    /// `snapshot.files.len()`, the indexed graph, not a second count.
    indexed_files: usize,
    edges: usize,
    entrypoints: usize,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
struct InfoReport {
    /// Decision recorded by `acquire_snapshot`: `cached`, `rebuilt`, or
    /// `ephemeral`. Info does not infer this by hashing the cache.
    acquisition: String,
    root: String,
    stack: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    preset: Option<String>,
    metadata: InfoMetadata,
    analysis: InfoAnalysis,
}

pub fn handle_info_command(opts: &InfoOptions, global: &GlobalOptions) -> DispatchResult {
    match prepare_info(opts, global) {
        Ok(rendered) => {
            println!("{rendered}");
            DispatchResult::Exit(0)
        }
        Err(error) => {
            eprintln!("[loct][error] {error}");
            DispatchResult::Exit(1)
        }
    }
}

fn prepare_info(opts: &InfoOptions, global: &GlobalOptions) -> io::Result<String> {
    let requested = opts.root.clone().unwrap_or_else(|| PathBuf::from("."));
    if !requested.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Root \"{}\" is not a directory", requested.display()),
        ));
    }
    let root = requested.canonicalize().unwrap_or(requested);
    let acquired = crate::snapshot::acquire_snapshot_with_provenance(
        std::slice::from_ref(&root),
        crate::snapshot::SnapshotReusePolicy::Strict,
        &super::super::acquire_options_from_global(global),
    )?;
    let report = report_from_snapshot(&acquired.snapshot, &root, acquired.provenance.as_str());
    if global.json {
        serde_json::to_string_pretty(&report)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    } else {
        Ok(render_text(&report))
    }
}

fn report_from_snapshot(
    snapshot: &crate::snapshot::Snapshot,
    root: &Path,
    acquisition: &str,
) -> InfoReport {
    let meta = &snapshot.metadata;
    let mut languages: Vec<String> = meta.languages.iter().cloned().collect();
    languages.sort();
    let stack = crate::detect::detect_stack(root);
    let stack_label = if stack.description.is_empty() {
        "unknown".to_string()
    } else {
        stack.description
    };
    InfoReport {
        acquisition: acquisition.to_string(),
        root: root.display().to_string(),
        stack: stack_label,
        preset: stack.preset_name,
        metadata: InfoMetadata {
            schema_version: meta.schema_version.clone(),
            analysis_generation: meta.analysis_generation.clone(),
            generated_at: meta.generated_at.clone(),
            roots: meta.roots.clone(),
            languages,
            file_count: meta.file_count,
            total_loc: meta.total_loc,
            scan_duration_ms: meta.scan_duration_ms,
            git_repo: meta.git_repo.clone(),
            git_owner_repo: meta.git_owner_repo.clone(),
            git_branch: meta.git_branch.clone(),
            git_commit: meta.git_commit.clone(),
            git_scan_id: meta.git_scan_id.clone(),
        },
        analysis: InfoAnalysis {
            indexed_files: snapshot.files.len(),
            edges: snapshot.edges.len(),
            entrypoints: meta.entrypoints.len(),
        },
    }
}

fn render_text(report: &InfoReport) -> String {
    let mut out = String::new();
    out.push_str(&format!("Acquisition: {}\n", report.acquisition));
    out.push_str(&format!("Root: {}\n", report.root));
    out.push_str(&format!("Stack: {}\n", report.stack));
    if let Some(preset) = &report.preset {
        out.push_str(&format!("Preset: {preset}\n"));
    }
    out.push_str(&format!("Schema: {}\n", report.metadata.schema_version));
    out.push_str(&format!(
        "Analysis generation: {}\n",
        report.metadata.analysis_generation
    ));
    out.push_str(&format!("Generated: {}\n", report.metadata.generated_at));
    out.push_str(&format!(
        "Git: {} {} {}\n",
        report.metadata.git_branch.as_deref().unwrap_or("-"),
        report.metadata.git_commit.as_deref().unwrap_or("-"),
        report.metadata.git_scan_id.as_deref().unwrap_or("-")
    ));
    if report.metadata.roots.is_empty() {
        out.push_str("Roots: -\n");
    } else {
        out.push_str("Roots:\n");
        for root in &report.metadata.roots {
            out.push_str(&format!("  {root}\n"));
        }
    }
    if report.metadata.languages.is_empty() {
        out.push_str("Languages: -\n");
    } else {
        out.push_str(&format!(
            "Languages: {}\n",
            report.metadata.languages.join(", ")
        ));
    }
    out.push_str(&format!("Files: {}\n", report.metadata.file_count));
    out.push_str(&format!(
        "Indexed files: {}\n",
        report.analysis.indexed_files
    ));
    out.push_str(&format!("Edges: {}\n", report.analysis.edges));
    out.push_str(&format!("Lines: {}\n", report.metadata.total_loc));
    out.push_str(&format!("Entrypoints: {}\n", report.analysis.entrypoints));
    out
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use sha2::{Digest, Sha256};

    use super::*;
    use crate::cli::command::{Command, ParsedCommand};
    use crate::snapshot::Snapshot;

    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;

    /// Full map of one owned isolated cache namespace: the `TempDir` from
    /// `snapshot::test_env::isolated_cache`, not a single project bucket.
    ///
    /// The owned root is recorded even when it has no children, so an empty
    /// directory is distinct from a path that does not exist. Every directory,
    /// file, and symlink under that root is recorded. Files carry inode, mtime,
    /// length, and bytes, so a same-byte rewrite is visible. A metadata or read
    /// error fails the test. An absent root is an empty map.
    fn owned_namespace_map(cache_root: &Path) -> BTreeMap<String, String> {
        owned_namespace_map_result(cache_root).expect("owned isolated cache map")
    }

    fn owned_namespace_map_result(cache_root: &Path) -> io::Result<BTreeMap<String, String>> {
        let mut out = BTreeMap::new();
        match std::fs::symlink_metadata(cache_root) {
            Ok(meta) if meta.file_type().is_dir() => {
                out.insert(".".to_string(), format!("dir:{}", file_stamp(&meta)?));
                collect_owned(cache_root, cache_root, &mut out)?;
            }
            Ok(meta) if meta.file_type().is_symlink() => {
                record_owned(&mut out, ".".to_string(), cache_root)?;
            }
            Ok(meta) => {
                return Err(io::Error::other(format!(
                    "owned cache namespace is not a directory ({})",
                    file_stamp(&meta)?
                )));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        Ok(out)
    }

    fn collect_owned(
        dir: &Path,
        base: &Path,
        out: &mut BTreeMap<String, String>,
    ) -> io::Result<()> {
        // Walk only the test-owned isolated cache directory passed as `dir`.
        // nosemgrep: rust.actix.path-traversal.tainted-path.tainted-path
        for entry in std::fs::read_dir(dir)? {
            let path = entry?.path();
            let rel = path
                .strip_prefix(base)
                .unwrap_or(path.as_path())
                .to_string_lossy()
                .replace('\\', "/");
            let meta = std::fs::symlink_metadata(&path)?;
            if meta.file_type().is_symlink() {
                record_owned(out, rel, &path)?;
            } else if meta.file_type().is_dir() {
                out.insert(format!("{rel}/"), format!("dir:{}", file_stamp(&meta)?));
                collect_owned(&path, base, out)?;
            } else {
                record_owned(out, rel, &path)?;
            }
        }
        Ok(())
    }

    fn record_owned(
        out: &mut BTreeMap<String, String>,
        key: String,
        path: &Path,
    ) -> io::Result<()> {
        let meta = std::fs::symlink_metadata(path)?;
        if meta.file_type().is_symlink() {
            // Symlink target inside the test-owned cache map, not a request path.
            // nosemgrep: rust.actix.path-traversal.tainted-path.tainted-path
            let target = std::fs::read_link(path)?;
            out.insert(
                key,
                format!("symlink:{}:{}", target.display(), file_stamp(&meta)?),
            );
        } else if meta.file_type().is_file() {
            // Bytes of a regular file recorded from the test-owned cache map.
            // nosemgrep: rust.actix.path-traversal.tainted-path.tainted-path
            let bytes = std::fs::read(path)?;
            // SQLite WAL scratch sidecars are not publication state: a
            // read-only WAL open legitimately touches `-shm` metadata
            // without changing any published byte. Record content only.
            if key.ends_with(".db-shm") || key.ends_with(".db-wal") {
                out.insert(
                    key,
                    format!("wal-scratch:len:{}:sha:{}", bytes.len(), sha256_hex(&bytes)),
                );
                return Ok(());
            }
            out.insert(
                key,
                format!("file:{}:sha:{}", file_stamp(&meta)?, sha256_hex(&bytes)),
            );
        } else if meta.file_type().is_dir() {
            out.insert(key, format!("dir:{}", file_stamp(&meta)?));
        } else {
            return Err(io::Error::other(format!(
                "unsupported fixture cache entry {key}"
            )));
        }
        Ok(())
    }

    fn file_stamp(meta: &std::fs::Metadata) -> io::Result<String> {
        let modified = meta.modified()?;
        let nanos = modified
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0);
        #[cfg(unix)]
        let ino = meta.ino();
        #[cfg(not(unix))]
        let ino = 0u64;
        Ok(format!("ino:{ino}:mtime_ns:{nanos}:len:{}", meta.len()))
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        Sha256::digest(bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    fn git(root: &Path, args: &[&str]) {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(root)
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn tiny_repo() -> tempfile::TempDir {
        let tmp = tempfile::TempDir::new().expect("temp repo");
        let root = tmp.path();
        std::fs::write(
            root.join("pyproject.toml"),
            "[project]\nname = \"tiny\"\nversion = \"0.0.1\"\n",
        )
        .expect("pyproject");
        std::fs::write(root.join("alpha.py"), "def hello():\n    return 1\n").expect("alpha");
        std::fs::write(
            root.join("beta.py"),
            "import alpha\n\ndef use():\n    return alpha.hello()\n",
        )
        .expect("beta");
        git(root, &["init"]);
        git(root, &["config", "user.email", "agents@vetcoders.io"]);
        git(root, &["config", "user.name", "info-test"]);
        git(root, &["add", "."]);
        git(root, &["commit", "-m", "init"]);
        tmp
    }

    fn info_global(json: bool, no_scan: bool, fail_stale: bool, fresh: bool) -> GlobalOptions {
        GlobalOptions {
            json,
            quiet: true,
            no_scan,
            fail_stale,
            fresh,
            ..GlobalOptions::default()
        }
    }

    fn run(root: &Path, global: GlobalOptions) -> io::Result<String> {
        prepare_info(
            &InfoOptions {
                root: Some(root.to_path_buf()),
            },
            &global,
        )
    }

    #[test]
    #[serial_test::serial]
    fn missing_strict_refuses_without_writing_cache() {
        let (cache, _guard) = crate::snapshot::test_env::isolated_cache();
        let repo = tiny_repo();
        let root = repo.path();
        let before = owned_namespace_map(cache.path());
        assert!(
            before.contains_key("."),
            "empty owned cache root {} must be visible",
            cache.path().display()
        );
        assert_eq!(
            before.len(),
            1,
            "fresh isolated cache {} has no project, lock, or sidecar",
            cache.path().display()
        );
        let error = run(root, info_global(true, true, true, false)).expect_err("missing strict");
        assert!(
            error.to_string().contains("--no-scan"),
            "unexpected error: {error}"
        );
        assert_eq!(owned_namespace_map(cache.path()), before);
        let parsed = ParsedCommand::new(
            Command::Info(InfoOptions {
                root: Some(root.to_path_buf()),
            }),
            info_global(true, true, true, false),
        );
        assert!(matches!(
            super::super::super::dispatch_command(&parsed),
            DispatchResult::Exit(1)
        ));
        assert_eq!(owned_namespace_map(cache.path()), before);
    }

    #[test]
    #[serial_test::serial]
    fn default_rebuild_then_warm_strict_reports_the_indexed_graph() {
        let (cache, _guard) = crate::snapshot::test_env::isolated_cache();
        let repo = tiny_repo();
        let root = repo.path();

        let rendered = run(root, info_global(true, false, false, false)).expect("default info");
        let report: serde_json::Value = serde_json::from_str(&rendered).expect("json");
        assert_eq!(report["acquisition"], "rebuilt");
        assert_eq!(report["stack"], "Detected: Python");
        let snapshot = Snapshot::load(root).expect("saved snapshot");
        assert_eq!(report["analysis"]["indexed_files"], snapshot.files.len());
        assert_eq!(report["analysis"]["edges"], snapshot.edges.len());
        assert_eq!(
            report["metadata"]["file_count"],
            snapshot.metadata.file_count
        );
        assert_eq!(report["metadata"]["file_count"], snapshot.files.len());
        assert!(
            snapshot
                .files
                .iter()
                .any(|file| file.path.ends_with("alpha.py"))
        );
        assert!(
            snapshot
                .files
                .iter()
                .any(|file| file.path.ends_with("beta.py"))
        );
        assert!(snapshot.metadata.languages.iter().any(|lang| lang == "py"));
        assert!(
            snapshot
                .edges
                .iter()
                .any(|edge| { edge.from.ends_with("beta.py") && edge.to.ends_with("alpha.py") }),
            "indexed edges: {:?}",
            snapshot
                .edges
                .iter()
                .map(|edge| format!("{} -> {}", edge.from, edge.to))
                .collect::<Vec<_>>()
        );
        let languages = report["metadata"]["languages"]
            .as_array()
            .expect("languages");
        assert!(languages.iter().any(|lang| lang == "py"));
        assert!(
            report["metadata"]["git_commit"]
                .as_str()
                .is_some_and(|commit| !commit.is_empty())
        );

        let warm_digest = owned_namespace_map(cache.path());
        let warm = run(root, info_global(true, true, true, false)).expect("warm strict");
        let warm_report: serde_json::Value = serde_json::from_str(&warm).expect("warm json");
        assert_eq!(warm_report["acquisition"], "cached");
        assert_eq!(warm_report["analysis"], report["analysis"]);
        assert_eq!(
            warm_report["metadata"]["analysis_generation"],
            report["metadata"]["analysis_generation"]
        );
        assert_eq!(owned_namespace_map(cache.path()), warm_digest);

        let text = run(root, info_global(false, true, true, false)).expect("text");
        assert!(text.contains("Acquisition: cached\n"));
        assert!(text.contains("Stack: Detected: Python\n"));
        assert!(text.contains("Languages: py\n") || text.contains("py"));
        assert!(text.contains(&format!("Indexed files: {}\n", snapshot.files.len())));
        assert!(text.contains(&format!("Edges: {}\n", snapshot.edges.len())));
        assert!(!text.contains("Next steps:"));
        assert_eq!(owned_namespace_map(cache.path()), warm_digest);
    }

    #[test]
    #[serial_test::serial]
    fn strict_modes_refuse_corrupt_old_generation_and_stale_without_writes() {
        let (cache, _guard) = crate::snapshot::test_env::isolated_cache();
        let repo = tiny_repo();
        let root = repo.path();
        run(root, info_global(true, false, false, false)).expect("seed");
        let good = owned_namespace_map(cache.path());

        let conflict = run(root, info_global(true, true, true, true)).expect_err("fresh conflict");
        assert!(
            conflict.to_string().contains("conflicts"),
            "unexpected error: {conflict}"
        );
        assert_eq!(owned_namespace_map(cache.path()), good);

        // DB-first cutover: the authoritative publication is snapshot.db, so
        // the corruption probe targets the store, not the legacy JSON alias.
        let path =
            crate::snapshot_db::checkout_dir(root).join(crate::snapshot_db::SNAPSHOT_DB_FILE);
        let corrupt = b"{not-a-sqlite-database";
        std::fs::write(&path, corrupt).expect("corrupt");
        // Drop stale WAL sidecars so the corruption is what readers see.
        for sidecar in [
            crate::snapshot_db::SNAPSHOT_DB_WAL,
            crate::snapshot_db::SNAPSHOT_DB_SHM,
        ] {
            let _ = std::fs::remove_file(path.with_file_name(sidecar));
        }
        let corrupted = owned_namespace_map(cache.path());
        assert_ne!(corrupted, good);
        let error = run(root, info_global(true, false, true, false)).expect_err("corrupt");
        assert!(
            error.to_string().contains("incompatible or invalid")
                || error.to_string().contains("invalid")
                || error.to_string().contains("unreadable"),
            "unexpected error: {error}"
        );
        assert_eq!(std::fs::read(&path).expect("corrupt bytes"), corrupt);
        assert_eq!(owned_namespace_map(cache.path()), corrupted);

        run(root, info_global(true, false, false, true)).expect("repair");
        let mut snapshot = Snapshot::load(root).expect("repaired");
        snapshot.metadata.analysis_generation = "obsolete".into();
        snapshot.save(root).expect("save old generation");
        // Warm-up read: the first WAL reader after a save materializes the
        // `-shm`/`-wal` scratch sidecars. Capture the digest once they exist
        // so the repeat-read comparison measures published bytes only.
        let _ = run(root, info_global(true, true, true, false));
        let old = owned_namespace_map(cache.path());
        let error = run(root, info_global(true, true, true, false)).expect_err("old generation");
        assert!(
            error.to_string().contains("analysis generation"),
            "unexpected error: {error}"
        );
        assert_eq!(owned_namespace_map(cache.path()), old);

        run(root, info_global(true, false, false, true)).expect("refresh");
        let _ = run(root, info_global(true, true, true, false));
        let fresh = owned_namespace_map(cache.path());
        std::fs::write(root.join("alpha.py"), "def hello():\n    return 2\n").expect("edit");
        git(root, &["add", "alpha.py"]);
        git(root, &["commit", "-m", "move head"]);
        let error = run(root, info_global(true, true, true, false)).expect_err("stale head");
        assert!(
            error.to_string().contains("stale"),
            "unexpected error: {error}"
        );
        assert_eq!(owned_namespace_map(cache.path()), fresh);
    }

    #[test]
    #[serial_test::serial]
    fn include_ignored_is_ephemeral_and_leaves_the_cache_bytes() {
        let (cache, _guard) = crate::snapshot::test_env::isolated_cache();
        let repo = tiny_repo();
        let root = repo.path();
        run(root, info_global(true, false, false, false)).expect("seed");
        let digest = owned_namespace_map(cache.path());
        let mut global = info_global(true, false, false, false);
        global.include_ignored = true;
        let rendered = run(root, global).expect("ephemeral info");
        let report: serde_json::Value = serde_json::from_str(&rendered).expect("json");
        assert_eq!(report["acquisition"], "ephemeral");
        assert_eq!(owned_namespace_map(cache.path()), digest);
    }

    #[test]
    #[serial_test::serial]
    fn observer_sees_empty_directory_and_unexpected_sidecar() {
        let (cache, _guard) = crate::snapshot::test_env::isolated_cache();
        let owned = cache.path();
        let absent = owned_namespace_map_result(&owned.join("does-not-exist"))
            .expect("absent namespace read");
        assert!(
            absent.is_empty(),
            "absent path under {} must stay an empty map",
            owned.display()
        );

        let before = owned_namespace_map(owned);
        assert!(
            before.contains_key("."),
            "owned root {} must be recorded while empty",
            owned.display()
        );
        assert_eq!(before.len(), 1, "owned root {}", owned.display());

        std::fs::create_dir(owned.join("unexpected-empty")).expect("empty directory");
        std::fs::write(owned.join("unexpected-sidecar"), b"side").expect("sidecar");
        let after = owned_namespace_map(owned);
        assert_ne!(after, before);
        let empty = after
            .get("unexpected-empty/")
            .expect("empty directory entry");
        assert!(empty.starts_with("dir:"), "{empty}");
        assert!(empty.contains("ino:"), "{empty}");
        assert!(empty.contains("mtime_ns:"), "{empty}");
        let sidecar = after.get("unexpected-sidecar").expect("sidecar entry");
        assert!(sidecar.contains("sha:"), "{sidecar}");
        assert!(sidecar.contains("ino:"), "{sidecar}");
        assert!(sidecar.contains("mtime_ns:"), "{sidecar}");
        assert!(sidecar.contains("len:"), "{sidecar}");
    }

    #[test]
    fn info_help_describes_acquisition_not_a_private_cache() {
        let help = Command::format_command_help("info").expect("info help");
        assert!(help.contains("Prints snapshot metadata, detected stack, and analysis summary."));
        assert!(help.contains("common freshness authority"));
        assert!(help.contains("does not write the cache"));
        assert!(help.contains("--fresh"));
        assert!(help.contains("--no-scan"));
    }
}
