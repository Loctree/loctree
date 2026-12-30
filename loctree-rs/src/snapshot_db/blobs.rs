//! Content-addressed cross-worktree analysis seeds:
//! `<cache>/blobs/<ANALYSIS_GENERATION>/analyses.db`.
//!
//! Keys identify the source bytes and scan settings. A matching row is only a
//! candidate: the root scanner checks the resolver probes against the receiving
//! tree before reusing links. Rust and Cargo bindings are made in that tree.

use super::schema::{self, sql_err};
use crate::snapshot::{ANALYSIS_GENERATION, Snapshot, sha256_hex};
use crate::types::{FileAnalysis, ImportEntry, ImportResolutionKind};
use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// Directory under the cache base holding one seed database per analysis
/// generation.
pub const BLOBS_DIR: &str = "blobs";

/// Seed database file name.
pub const ANALYSES_DB_FILE: &str = "analyses.db";

/// Shared-store writes never wait long: seeding is optional.
const SEED_WRITE_BUSY: Duration = Duration::from_millis(250);

/// Upper bound on files hashed while seeding one checkout.
const MAX_SEED_CANDIDATES: usize = 200_000;

/// Directory segment for the current analysis generation. Restricted to a
/// path-safe alphabet so a future generation string can never escape.
pub fn generation_segment() -> String {
    ANALYSIS_GENERATION
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// `<cache>/blobs/<generation>/analyses.db` for the cache serving `root`.
pub fn analyses_db_path(root: &Path) -> PathBuf {
    crate::snapshot::store_cache_base(root)
        .join(BLOBS_DIR)
        .join(generation_segment())
        .join(ANALYSES_DB_FILE)
}

/// Resolver fingerprint derived from the root-relative analysis profile
/// (scan flags, config, tsconfig inputs). Identical settings in two
/// worktrees produce the same fingerprint; absolute roots never enter it.
pub fn resolver_fingerprint(analysis_profile: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(b"loctree-resolver-fingerprint-v2\0");
    hash.update(analysis_profile.as_bytes());
    sha256_hex(hash.finalize())
}

/// Content address of one analysis.
pub fn seed_key(rel_path: &str, content_hash: &str, resolver_fingerprint: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(ANALYSIS_GENERATION.as_bytes());
    hash.update([0u8]);
    hash.update(rel_path.as_bytes());
    hash.update([0u8]);
    hash.update(content_hash.as_bytes());
    hash.update([0u8]);
    hash.update(resolver_fingerprint.as_bytes());
    sha256_hex(hash.finalize())
}

/// Store only useful seed candidates. Passing this filter does not authorize
/// reuse: a higher-priority target can appear even if all old targets exist.
pub fn seed_is_sound(analysis: &FileAnalysis, file_set: &HashSet<String>) -> bool {
    for import in &analysis.imports {
        match import.resolved_path.as_deref() {
            Some(target) => {
                if !file_set.contains(&super::checkout::normalize_rel(target)) {
                    return false;
                }
            }
            None if import_is_relative(import) => return false,
            None => {}
        }
    }
    for reexport in &analysis.reexports {
        match reexport.resolved.as_deref() {
            Some(target) => {
                if !file_set.contains(&super::checkout::normalize_rel(target)) {
                    return false;
                }
            }
            None if reexport.source.starts_with('.') => return false,
            None => {}
        }
    }
    true
}

fn import_is_relative(import: &ImportEntry) -> bool {
    import.source_raw.starts_with('.')
        || import.source.starts_with('.')
        || import.is_super_relative
        || import.is_self_relative
        || import.is_crate_relative
        || import.is_mod_declaration
        || matches!(import.resolution, ImportResolutionKind::Local)
}

/// Record a clean-tree scan's analyses into the shared seed store.
///
/// Fails open: a busy or unwritable shared database returns `Ok(0)`.
/// Only rows that are already sound for the snapshot's own file set are
/// recorded, so a seed never carries a dangling edge out of its origin.
pub(crate) fn record_clean_tree(root: &Path, snapshot: &Snapshot) -> io::Result<usize> {
    if snapshot.metadata.analysis_generation != ANALYSIS_GENERATION
        || snapshot.metadata.analysis_profile.is_empty()
        || !matches!(snapshot.metadata.roots.as_slice(), [scope] if Path::new(scope) == root)
    {
        return Ok(0);
    }
    let fingerprint = resolver_fingerprint(&snapshot.metadata.analysis_profile);
    let file_set: HashSet<String> = snapshot.files.iter().map(|f| f.path.clone()).collect();
    // Shared lease: `loct cache clean` takes the same lock exclusively before
    // unlinking this generation's bucket, so the write never races a removal.
    let _lease = match crate::snapshot::try_acquire_blobs_shared_lease_in(
        &crate::snapshot::store_cache_base(root),
        &generation_segment(),
    ) {
        Ok(Some(lease)) => lease,
        // GC owns the bucket or the lock file is unusable: optimisation miss.
        Ok(None) | Err(_) => return Ok(0),
    };
    // Fail open: a busy, locked or unwritable shared store is an
    // optimisation miss, never a scan failure.
    Ok(record_into(&analyses_db_path(root), snapshot, &fingerprint, &file_set).unwrap_or(0))
}

fn record_into(
    db_path: &Path,
    snapshot: &Snapshot,
    fingerprint: &str,
    file_set: &HashSet<String>,
) -> io::Result<usize> {
    if let Some(dir) = db_path.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(sql_err)?;
    conn.busy_timeout(SEED_WRITE_BUSY).map_err(sql_err)?;
    schema::enable_wal_or_truncate(&conn)?;
    schema::ensure_blobs_schema(&conn)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql_err)?;
    let mut inserted = 0usize;
    {
        let mut exists = tx
            .prepare("SELECT 1 FROM analyses WHERE seed_key = ?1")
            .map_err(sql_err)?;
        let mut insert = tx
            .prepare(
                "INSERT OR IGNORE INTO analyses \
                 (seed_key, rel_path, content_hash, resolver_fingerprint, payload_json) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )
            .map_err(sql_err)?;
        for file in &snapshot.files {
            if file.content_hash.is_empty()
                || file
                    .scan_reuse
                    .as_ref()
                    .is_none_or(|inputs| inputs.context_key.is_none())
                || !seed_is_sound(file, file_set)
            {
                continue;
            }
            let key = seed_key(&file.path, &file.content_hash, fingerprint);
            // Skip serialisation for rows another worktree already recorded.
            if exists.exists([key.as_str()]).map_err(sql_err)? {
                continue;
            }
            let mut parser = file.clone();
            crate::analyzer::root_scan::restore_parse_projection(&mut parser);
            parser.cargo_targets.clear();
            parser.crate_membership = None;
            if parser.language == "rs" {
                if let Some(inputs) = parser.scan_reuse.as_ref() {
                    for (import, resolution) in parser.imports.iter_mut().zip(&inputs.rust_imports)
                    {
                        import.resolved_path = None;
                        import.resolution = *resolution;
                    }
                }
                for export in &mut parser.reexports {
                    export.resolved = None;
                }
            }
            let payload = serde_json::to_string(&parser)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
            inserted += insert
                .execute(params![
                    key,
                    file.path,
                    file.content_hash,
                    fingerprint,
                    payload
                ])
                .map_err(sql_err)?;
        }
    }
    tx.commit().map_err(sql_err)?;
    Ok(inserted)
}

/// Seed `cached_analyses` for a checkout that has no reusable analyses of
/// its own, from analyses recorded by sibling worktrees.
///
/// Returned entries remain candidates until the scanner validates their link
/// inputs. Restamp metadata from disk so the normal source check can verify
/// them like any other cached analysis.
pub(crate) fn seed_analyses(
    root: &Path,
    analysis_profile: &str,
) -> io::Result<HashMap<String, FileAnalysis>> {
    let mut seeded = HashMap::new();
    if analysis_profile.is_empty() {
        return Ok(seeded);
    }
    let db_path = analyses_db_path(root);
    if !db_path.is_file() || crate::snapshot::validate_cache_path_for_root(root, &db_path).is_err()
    {
        return Ok(seeded);
    }
    // Shared lease against a concurrent `loct cache clean` of this
    // generation's bucket; absence of the lease is a seeding miss, not an
    // error (fail open).
    let _lease = match crate::snapshot::try_acquire_blobs_shared_lease_in(
        &crate::snapshot::store_cache_base(root),
        &generation_segment(),
    ) {
        Ok(Some(lease)) => lease,
        Ok(None) | Err(_) => return Ok(seeded),
    };
    let Some(file_set) = checkout_file_set(root) else {
        return Ok(seeded);
    };
    let fingerprint = resolver_fingerprint(analysis_profile);
    let conn = match open_seed_reader(&db_path) {
        Ok(Some(conn)) => conn,
        Ok(None) => return Ok(seeded),
        Err(_) => return Ok(seeded), // fail open
    };
    let mut candidates = match conn.prepare(
        "SELECT seed_key, content_hash, payload_json FROM analyses \
         WHERE rel_path = ?1 AND resolver_fingerprint = ?2",
    ) {
        Ok(stmt) => stmt,
        Err(_) => return Ok(seeded),
    };

    let mut ordered: Vec<&String> = file_set.iter().collect();
    ordered.sort();
    for rel in ordered.into_iter().take(MAX_SEED_CANDIDATES) {
        let rows: Vec<(String, String, String)> = match candidates
            .query_map(params![rel, fingerprint], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
        {
            Ok(rows) => rows,
            Err(_) => return Ok(seeded),
        };
        if rows.is_empty() {
            continue;
        }
        let path = root.join(rel);
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        // Read a regular file under the scan root; symlinks and non-files are skipped above.
        let Ok(bytes) = crate::fs_utils::read_within(root, &path) else {
            continue;
        };
        let current_hash = sha256_hex(Sha256::digest(&bytes));
        let Some((key, _, payload)) = rows.iter().find(|(_, hash, _)| *hash == current_hash) else {
            continue;
        };
        if *key != seed_key(rel, &current_hash, &fingerprint) {
            continue;
        }
        let Ok(mut analysis) = serde_json::from_str::<FileAnalysis>(payload) else {
            continue;
        };
        if analysis.path != *rel || analysis.content_hash != current_hash {
            continue;
        }
        let Some(inputs) = &analysis.scan_reuse else {
            continue;
        };
        if !inputs.parse.is_portable()
            || inputs.context_key.is_none()
            || analysis.imports.iter().any(|import| {
                Path::new(&import.source_raw).is_absolute()
                    || Path::new(&import.source).is_absolute()
            })
            || analysis
                .reexports
                .iter()
                .any(|export| Path::new(&export.source).is_absolute())
        {
            continue;
        }
        analysis.size = meta.len();
        analysis.mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if analysis.mtime == 0 {
            continue;
        }
        seeded.insert(rel.clone(), analysis);
    }
    Ok(seeded)
}

fn open_seed_reader(db_path: &Path) -> io::Result<Option<Connection>> {
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(sql_err)?;
    conn.busy_timeout(SEED_WRITE_BUSY).map_err(sql_err)?;
    let version = schema::user_version(&conn)?;
    if version == 0 || version > schema::BLOBS_SCHEMA_VERSION {
        return Ok(None);
    }
    Ok(Some(conn))
}

/// Tracked plus untracked-but-not-ignored files of the current checkout,
/// repository-relative with `/` separators. `None` outside git (no seeding
/// without an authoritative file universe).
fn checkout_file_set(root: &Path) -> Option<HashSet<String>> {
    let output = Command::new("git")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ])
        .current_dir(root)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(
        output
            .stdout
            .split(|byte| *byte == 0)
            .filter(|entry| !entry.is_empty())
            .filter_map(|entry| std::str::from_utf8(entry).ok())
            .map(|entry| entry.replace('\\', "/"))
            .collect(),
    )
}

/// Lightweight index of `(rel_path, content_hash)` rows inside `analyses.db`
/// used for dry-run and multi-round `--max-size` orphan estimation without
/// reading `payload_json` overflow pages.
#[derive(Debug, Default)]
pub(crate) struct BlobEntriesIndex {
    /// `(rel_path, content_hash)` with the approximate size of the row. Sizes
    /// differ by orders of magnitude, so counting rows would mislead a budget.
    pub(crate) rows: Vec<((String, String), u64)>,
    pub(crate) db_bytes: u64,
}

impl BlobEntriesIndex {
    pub(crate) fn total_rows(&self) -> usize {
        self.rows.len()
    }

    fn share(&self, part: u64, weight: u64) -> u64 {
        (self.db_bytes as u128 * part as u128 / weight.max(1) as u128) as u64
    }

    /// Approximate file size each referenced pair accounts for.
    pub(crate) fn bytes_by_ref(&self) -> HashMap<&(String, String), u64> {
        let weight = self.rows.iter().map(|(_, bytes)| bytes).sum();
        let mut sizes = HashMap::new();
        for (pair, bytes) in &self.rows {
            *sizes.entry(pair).or_default() += self.share(*bytes, weight);
        }
        sizes
    }

    pub(crate) fn estimate_gc(
        &self,
        live_refs: &HashSet<(String, String)>,
        dir_bytes: u64,
    ) -> (usize, usize, u64) {
        let total = self.rows.len();
        if total == 0 {
            return (0, 0, if live_refs.is_empty() { dir_bytes } else { 0 });
        }
        let (mut referenced, mut live_weight, mut weight) = (0, 0, 0);
        for (pair, bytes) in &self.rows {
            weight += bytes;
            if live_refs.contains(pair) {
                referenced += 1;
                live_weight += bytes;
            }
        }
        let orphaned = total.saturating_sub(referenced);
        let reclaim = if referenced == 0 {
            dir_bytes
        } else if orphaned == 0 {
            0
        } else {
            self.share(weight - live_weight, weight)
        };
        (referenced, orphaned, reclaim)
    }
}

/// Outcome of deleting orphaned seed rows and vacuuming `analyses.db`.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct BlobGcOutcome {
    pub(crate) removed_rows: usize,
    pub(crate) bytes_freed: u64,
}

pub(crate) fn analyses_db_footprint(db_path: &Path) -> u64 {
    let mut total = fs::metadata(db_path).map(|m| m.len()).unwrap_or(0);
    for suffix in ["-wal", "-shm"] {
        let mut sidecar = db_path.as_os_str().to_owned();
        sidecar.push(suffix);
        if let Ok(meta) = fs::metadata(PathBuf::from(sidecar)) {
            total = total.saturating_add(meta.len());
        }
    }
    total
}

/// Load `(rel_path, content_hash)` pairs from `analyses.db` read-only.
pub(crate) fn load_blob_entries_readonly(db_path: &Path) -> io::Result<Option<BlobEntriesIndex>> {
    let Some(conn) = schema::open_readonly_for_inspection(db_path)? else {
        return Ok(None);
    };
    let version = schema::user_version(&conn)?;
    if version == 0 || version > schema::BLOBS_SCHEMA_VERSION {
        return Ok(None);
    }
    let mut stmt = conn
        // `octet_length` does not read the payload itself. The constant covers
        // the hashes and the row headers in the table and its path index.
        .prepare(
            "SELECT rel_path, content_hash, octet_length(payload_json) \
             + 2 * octet_length(seed_key) + 2 * octet_length(rel_path) + 160 FROM analyses",
        )
        .map_err(sql_err)?;
    let rows_iter = stmt
        .query_map([], |row| {
            let pair = (row.get::<_, String>(0)?, row.get::<_, String>(1)?);
            Ok((pair, row.get::<_, i64>(2)?.max(1) as u64))
        })
        .map_err(sql_err)?;
    let mut rows = Vec::new();
    for row in rows_iter {
        rows.push(row.map_err(sql_err)?);
    }
    Ok(Some(BlobEntriesIndex {
        rows,
        db_bytes: analyses_db_footprint(db_path),
    }))
}

/// Delete rows from `analyses.db` whose `(rel_path, content_hash)` is not in
/// `live_refs`, then checkpoint and `VACUUM` so disk space is actually reclaimed.
///
/// Caller must hold `try_acquire_blobs_gc_lock_in` exclusively.
pub(crate) fn gc_orphan_rows(
    db_path: &Path,
    live_refs: &HashSet<(String, String)>,
) -> io::Result<BlobGcOutcome> {
    let before_bytes = analyses_db_footprint(db_path);
    let mut conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(sql_err)?;
    conn.busy_timeout(SEED_WRITE_BUSY).map_err(sql_err)?;
    let version = schema::user_version(&conn)?;
    if version == 0 || version > schema::BLOBS_SCHEMA_VERSION {
        return Ok(BlobGcOutcome::default());
    }

    let mut orphan_keys = Vec::new();
    {
        let mut stmt = conn
            .prepare("SELECT seed_key, rel_path, content_hash FROM analyses")
            .map_err(sql_err)?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(sql_err)?;
        for row in rows {
            let (seed_key, rel_path, content_hash) = row.map_err(sql_err)?;
            if !live_refs.contains(&(rel_path, content_hash)) {
                orphan_keys.push(seed_key);
            }
        }
    }

    if orphan_keys.is_empty() {
        return Ok(BlobGcOutcome {
            removed_rows: 0,
            bytes_freed: 0,
        });
    }

    {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql_err)?;
        tx.execute_batch(
            "CREATE TEMP TABLE IF NOT EXISTS gc_delete_keys (seed_key TEXT PRIMARY KEY NOT NULL); \
             DELETE FROM gc_delete_keys;",
        )
        .map_err(sql_err)?;
        {
            let mut insert_key = tx
                .prepare("INSERT OR IGNORE INTO gc_delete_keys (seed_key) VALUES (?1)")
                .map_err(sql_err)?;
            for key in &orphan_keys {
                insert_key.execute([key.as_str()]).map_err(sql_err)?;
            }
        }
        tx.execute(
            "DELETE FROM analyses WHERE seed_key IN (SELECT seed_key FROM gc_delete_keys)",
            [],
        )
        .map_err(sql_err)?;
        tx.commit().map_err(sql_err)?;
    }

    let _ = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
    conn.execute_batch("VACUUM").map_err(sql_err)?;
    let _ = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
    drop(conn);

    let after_bytes = analyses_db_footprint(db_path);
    Ok(BlobGcOutcome {
        removed_rows: orphan_keys.len(),
        bytes_freed: before_bytes.saturating_sub(after_bytes),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{ImportKind, ReexportEntry, ReexportKind};

    fn import(source_raw: &str, resolved: Option<&str>, local: bool) -> ImportEntry {
        ImportEntry {
            line: Some(1),
            source: source_raw.to_string(),
            source_raw: source_raw.to_string(),
            kind: ImportKind::Static,
            resolved_path: resolved.map(str::to_string),
            is_bare: !source_raw.starts_with('.'),
            symbols: Vec::new(),
            resolution: if local {
                ImportResolutionKind::Local
            } else {
                ImportResolutionKind::Unknown
            },
            is_type_checking: false,
            is_lazy: false,
            is_crate_relative: false,
            is_super_relative: false,
            is_self_relative: false,
            is_mod_declaration: false,
            raw_path: String::new(),
        }
    }

    fn files(paths: &[&str]) -> HashSet<String> {
        paths.iter().map(|p| p.to_string()).collect()
    }

    #[test]
    fn seed_key_separates_fields() {
        let a = seed_key("ab", "c", "fp");
        let b = seed_key("a", "bc", "fp");
        assert_ne!(a, b, "NUL separators keep tuples unambiguous");
        assert_eq!(a, seed_key("ab", "c", "fp"));
        assert_ne!(a, seed_key("ab", "c", "other-fp"));
    }

    #[test]
    fn sound_seed_requires_resolved_targets_in_current_checkout() {
        let mut analysis = FileAnalysis {
            path: "src/a.ts".into(),
            ..Default::default()
        };
        analysis.imports.push(import("./b", Some("src/b.ts"), true));
        analysis.imports.push(import("react", None, false));
        assert!(seed_is_sound(&analysis, &files(&["src/a.ts", "src/b.ts"])));
        assert!(
            !seed_is_sound(&analysis, &files(&["src/a.ts"])),
            "a resolved target missing from this checkout must force re-analysis"
        );
    }

    #[test]
    fn unresolved_relative_imports_are_never_seeded() {
        let mut analysis = FileAnalysis {
            path: "src/a.ts".into(),
            ..Default::default()
        };
        analysis.imports.push(import("./gone", None, false));
        assert!(!seed_is_sound(&analysis, &files(&["src/a.ts"])));

        let mut rust = FileAnalysis {
            path: "src/lib.rs".into(),
            ..Default::default()
        };
        let mut entry = import("crate::missing", None, false);
        entry.is_crate_relative = true;
        rust.imports.push(entry);
        assert!(!seed_is_sound(&rust, &files(&["src/lib.rs"])));
    }

    #[test]
    fn reexports_follow_the_same_rule() {
        let mut analysis = FileAnalysis {
            path: "src/index.ts".into(),
            ..Default::default()
        };
        analysis.reexports.push(ReexportEntry {
            source: "./x".into(),
            kind: ReexportKind::Star,
            resolved: Some("src/x.ts".into()),
        });
        assert!(seed_is_sound(
            &analysis,
            &files(&["src/index.ts", "src/x.ts"])
        ));
        assert!(!seed_is_sound(&analysis, &files(&["src/index.ts"])));
    }

    #[test]
    fn generation_segment_is_path_safe() {
        let segment = generation_segment();
        assert!(!segment.contains('/'));
        assert!(!segment.contains(".."));
        assert!(!segment.is_empty());
    }
}
