//! Sealed per-checkout snapshot store: `<cache>/checkouts/<checkout_id>/snapshot-v<number>.db`.
//!
//! - One writer per checkout. The caller (`Snapshot::save`) already holds the
//!   bounded project lock; SQLite's `BEGIN IMMEDIATE` plus a bounded
//!   `busy_timeout` is the second, in-database fence.
//! - Every scan is committed in ONE transaction that bumps the monotonic
//!   `meta.generation`. Readers in WAL mode see either the previous or the
//!   new generation, never a mix.
//! - Query readers open read-only. Immutable mode requires a non-writable
//!   database and directory and an absent WAL sidecar.
//! - The database is never hard-linked or shared between checkouts.

use super::schema::{self, sql_err};
use super::{INVALID_MARKER, SNAPSHOT_DB_FILE, SNAPSHOT_DB_SHM, SNAPSHOT_DB_WAL};
use crate::fs_utils::GatherDiagnostics;
use crate::semantic::SemanticFacts;
use crate::snapshot::{
    ANALYSIS_GENERATION, BarrelFile, CommandBridge, EventBridge, GraphEdge, LockRole, Snapshot,
    SnapshotMetadata, lock_budget, validate_cache_path_for_root,
};
use crate::symbols::SymbolGraph;
use crate::types::FileAnalysis;
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// Directory under the cache base that holds one bucket per checkout.
pub const CHECKOUTS_DIR: &str = "checkouts";

/// Per-checkout bucket directory: `<cache>/checkouts/<checkout_id>/`.
///
/// `checkout_id` is `project_cache_id(root)`: the hash of the canonical
/// worktree root. It is never derived from `--git-common-dir`, the branch
/// name, or HEAD, so linked worktrees of one repository never share a bucket
/// and a branch switch inside one worktree keeps its bucket.
pub fn checkout_dir(root: &Path) -> PathBuf {
    crate::snapshot::store_cache_base(root)
        .join(CHECKOUTS_DIR)
        .join(crate::snapshot::project_cache_id(root))
}

pub(crate) fn checkout_db_path(root: &Path) -> PathBuf {
    checkout_dir(root).join(SNAPSHOT_DB_FILE)
}

/// True when this checkout has a published, non-invalidated store. Root
/// resolution treats it the way a legacy `.loctree/snapshot.json` marker
/// re-homed a scanned directory: under store-only saves nothing lands in the
/// scanned tree, so without this probe a scanned subdirectory of a larger
/// repository re-homes onto the parent's git root.
pub(crate) fn store_present(root: &Path) -> bool {
    let db = checkout_db_path(root);
    db.is_file()
        && validate_cache_path_for_root(root, &db).is_ok()
        && !db.with_file_name(INVALID_MARKER).exists()
}

/// A generation is ordered only among revisions of the same index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotRevision {
    pub index_id: Option<String>,
    pub generation: u64,
}

/// Cheap store summary for `doctor`, the LSP shim and `--no-rescan`. Built
/// from `meta` rows and git HEAD only: never hydrates file payloads.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreStatus {
    pub exists: bool,
    pub generation: u64,
    pub stale: bool,
    pub lock_owner_pid: Option<u32>,
    pub db_path: PathBuf,
    /// Journal mode the writer obtained (`wal`, or `truncate` on mounts
    /// without shared-memory support). `None` when no store exists.
    pub journal_mode: Option<String>,
}

/// Keep the lease outside the removable bucket. An opener racing retirement
/// must synchronize on the same inode even if the bucket is recreated.
/// A lease that releases its lock before the file closes. A program started
/// by another thread briefly holds a copy of the descriptor, and closing
/// alone would leave the checkout looking busy for that moment.
pub(crate) struct CheckoutLease(fs::File);

impl CheckoutLease {
    /// Take the lock only when nobody holds it.
    pub(crate) fn try_exclusive(file: fs::File) -> io::Result<Option<Self>> {
        Ok(fs4::fs_std::FileExt::try_lock_exclusive(&file)?.then_some(Self(file)))
    }
}

impl Drop for CheckoutLease {
    fn drop(&mut self) {
        let _ = fs4::fs_std::FileExt::unlock(&self.0);
    }
}

/// This is independent of the writer lock so WAL readers never block saves.
fn lease_file(dir: &Path) -> io::Result<fs::File> {
    let path = dir.with_extension("v15.lease");
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

pub(crate) fn try_checkout_retirement(dir: &Path) -> io::Result<CheckoutLease> {
    CheckoutLease::try_exclusive(lease_file(dir)?)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::WouldBlock, "active SQLite readers"))
}

/// Outcome of inspecting a per-checkout `snapshot database` for diagnostics.
/// Unlike [`CheckoutStore::open_read_only_at`], this reports schema-0,
/// newer-schema, or uncommitted databases as [`StoreInspection::Corrupt`]
/// rather than treating them as absent.
pub(crate) enum StoreInspection {
    Absent,
    Healthy { metadata: Box<SnapshotMetadata> },
    Corrupt(String),
}

/// Read-only handle on one checkout's `snapshot database`.
pub struct CheckoutStore {
    conn: Connection,
    // Fields drop in declaration order. Close SQLite before releasing GC.
    _lease: Option<CheckoutLease>,
    db_path: PathBuf,
}

impl std::fmt::Debug for CheckoutStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CheckoutStore")
            .field("db_path", &self.db_path)
            .finish_non_exhaustive()
    }
}

impl CheckoutStore {
    /// Open the checkout store read-only.
    ///
    /// `Ok(None)` when no committed store exists, when the store was written
    /// by a newer schema (`user_version` above this build), or when the last
    /// save marked it invalid.
    pub fn open_read_only(root: &Path) -> io::Result<Option<Self>> {
        let db_path = checkout_db_path(root);
        validate_cache_path_for_root(root, &db_path)?;
        Self::open_read_only_at(&db_path)
    }

    /// Inspect a checkout `snapshot database` path without hiding corrupt,
    /// schema-0, newer-schema, or uncommitted stores behind `Absent`.
    pub(crate) fn inspect_at(db_path: &Path) -> StoreInspection {
        let Ok((conn, lease)) = open_reader_connection(db_path) else {
            return inspect_via_conn(db_path, None);
        };
        inspect_via_conn(db_path, Some((conn, lease)))
    }

    /// Read-only inspection without a checkout lease. Intended for cache inventory.
    pub(crate) fn inspect_readonly_at(db_path: &Path) -> StoreInspection {
        match schema::open_readonly_for_inspection(db_path) {
            Ok(Some(conn)) => inspect_via_conn(db_path, Some((conn, None))),
            Ok(None) => StoreInspection::Absent,
            Err(err) => StoreInspection::Corrupt(format!("db open failed: {err}")),
        }
    }

    pub(crate) fn open_read_only_at(db_path: &Path) -> io::Result<Option<Self>> {
        match fs::symlink_metadata(db_path) {
            Ok(meta) if meta.file_type().is_file() => {}
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "snapshot store is not a regular file: {}",
                        db_path.display()
                    ),
                ));
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        }
        if db_path.with_file_name(INVALID_MARKER).exists() {
            return Ok(None);
        }
        let (conn, lease) = open_reader_connection(db_path)?;
        let version = schema::user_version(&conn)?;
        if version == 0 || version > schema::CHECKOUT_SCHEMA_VERSION {
            return Ok(None);
        }
        let store = Self {
            conn,
            _lease: lease,
            db_path: db_path.to_path_buf(),
        };
        // A bucket that never committed a generation (crash during creation)
        // is indistinguishable from "no store".
        if store.meta(schema::META_GENERATION)?.is_none() {
            return Ok(None);
        }
        Ok(Some(store))
    }

    /// Store summary without hydrating payloads.
    pub fn status(root: &Path) -> io::Result<StoreStatus> {
        Self::with_status(root, |status, _| Ok(status))
    }

    /// Read metadata and related point queries from one committed generation.
    /// An absent store still supplies a status, with no handle for queries.
    pub fn with_status<T>(
        root: &Path,
        read: impl FnOnce(StoreStatus, Option<&Self>) -> io::Result<T>,
    ) -> io::Result<T> {
        let db_path = checkout_db_path(root);
        let lock_owner_pid = crate::snapshot::snapshot_lock_owner_pid(root);
        let Some(store) = Self::open_read_only(root)? else {
            return read(
                StoreStatus {
                    exists: false,
                    generation: 0,
                    stale: true,
                    lock_owner_pid,
                    db_path,
                    journal_mode: None,
                },
                None,
            );
        };
        let _tx = store.conn.unchecked_transaction().map_err(sql_err)?;
        let generation = store.generation()?;
        let analysis = store.meta(schema::META_ANALYSIS_GENERATION)?;
        let mut stale = analysis.as_deref() != Some(ANALYSIS_GENERATION);
        if !stale && let Some(commit) = store.git_commit()? {
            stale = head_differs(root, &commit);
        }
        read(
            StoreStatus {
                exists: true,
                generation,
                stale,
                lock_owner_pid,
                db_path,
                journal_mode: store.meta(schema::META_JOURNAL_MODE)?,
            },
            Some(&store),
        )
    }

    /// Read just the saved digest, without decoding the file analysis.
    pub fn content_hash(&self, rel: &str) -> io::Result<Option<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT content_hash FROM files WHERE rel_path = ?1")
            .map_err(sql_err)?;
        stmt.query_row([normalize_rel(rel)], |row| row.get(0))
            .optional()
            .map_err(sql_err)
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    /// Monotonic scan generation committed by the last successful save.
    pub fn generation(&self) -> io::Result<u64> {
        let raw = self.meta(schema::META_GENERATION)?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "snapshot store has no committed generation",
            )
        })?;
        raw.parse::<u64>().map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("snapshot store generation is not a number: {raw}"),
            )
        })
    }

    pub fn revision(&self) -> io::Result<SnapshotRevision> {
        let _tx = self.conn.unchecked_transaction().map_err(sql_err)?;
        Ok(SnapshotRevision {
            index_id: self.meta(schema::META_INDEX_ID)?,
            generation: self.generation()?,
        })
    }

    /// `branch@commit` scan id recorded by the writer (`None` outside git).
    pub fn scan_id(&self) -> io::Result<Option<String>> {
        Ok(self
            .meta(schema::META_SCAN_ID)?
            .filter(|value| !value.is_empty()))
    }

    /// Binding to the JSON generation this store mirrors
    /// (`<payload_sha256>:<len>:<mtime_ns>`), `None` when the save that wrote
    /// it published no JSON.
    pub fn legacy_payload_sha256(&self) -> io::Result<Option<String>> {
        Ok(self
            .meta(schema::META_LEGACY_PAYLOAD_SHA256)?
            .filter(|value| !value.is_empty()))
    }

    pub fn git_commit(&self) -> io::Result<Option<String>> {
        Ok(self
            .meta(schema::META_GIT_COMMIT)?
            .filter(|value| !value.is_empty()))
    }

    pub(crate) fn meta(&self, key: &str) -> io::Result<Option<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT value FROM meta WHERE key = ?1")
            .map_err(sql_err)?;
        stmt.query_row([key], |row| row.get::<_, String>(0))
            .optional()
            .map_err(sql_err)
    }

    /// The snapshot's `metadata` section without hydrating payloads.
    pub fn metadata(&self) -> io::Result<SnapshotMetadata> {
        section(&self.conn, schema::SECTION_METADATA)?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "snapshot store is missing the metadata section",
            )
        })
    }

    /// Point query: one file's analysis by repository-relative path.
    pub fn file(&self, rel: &str) -> io::Result<Option<FileAnalysis>> {
        let rel = normalize_rel(rel);
        let mut stmt = self
            .conn
            .prepare("SELECT payload_json FROM files WHERE rel_path = ?1")
            .map_err(sql_err)?;
        let payload = stmt
            .query_row([rel.as_str()], |row| row.get::<_, String>(0))
            .optional()
            .map_err(sql_err)?;
        payload
            .map(|json| decode::<FileAnalysis>(&json))
            .transpose()
    }

    /// Edges whose target is `rel` (who imports `rel`).
    pub fn importers(&self, rel: &str) -> io::Result<Vec<GraphEdge>> {
        self.edges_where(
            "SELECT from_path, to_path, kind FROM edges WHERE to_path = ?1 ORDER BY from_path, kind",
            &normalize_rel(rel),
        )
    }

    /// Edges whose source is `rel` (what `rel` imports).
    pub fn dependencies(&self, rel: &str) -> io::Result<Vec<GraphEdge>> {
        self.edges_where(
            "SELECT from_path, to_path, kind FROM edges WHERE from_path = ?1 ORDER BY to_path, kind",
            &normalize_rel(rel),
        )
    }

    fn edges_where(&self, sql: &str, rel: &str) -> io::Result<Vec<GraphEdge>> {
        // `GraphEdge` is exactly `(from, to, label)`; the covering indexes
        // answer this without reading table rows. The
        // `graph_edge_wire_shape_is_from_to_label` test pins that equivalence.
        let mut stmt = self.conn.prepare(sql).map_err(sql_err)?;
        let rows = stmt
            .query_map([rel], |row| {
                Ok(GraphEdge {
                    from: row.get(0)?,
                    to: row.get(1)?,
                    label: row.get(2)?,
                })
            })
            .map_err(sql_err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(sql_err)
    }

    /// Files under a directory prefix, matched on whole path segments:
    /// `files_under("src/foo")` returns `src/foo` and `src/foo/**`, never
    /// `src/foobar.rs`. Uses an index range (`>= "p/" AND < "p0"`; `'0'` is
    /// the byte after `'/'`) instead of `LIKE`, so `%`/`_` in names are inert.
    pub fn files_under(&self, dir_prefix: &str) -> io::Result<Vec<String>> {
        let prefix = normalize_rel(dir_prefix);
        let prefix = prefix.trim_end_matches('/');
        let mut out = Vec::new();
        if prefix.is_empty() {
            let mut stmt = self
                .conn
                .prepare("SELECT rel_path FROM files ORDER BY rel_path")
                .map_err(sql_err)?;
            let rows = stmt
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(sql_err)?;
            for row in rows {
                out.push(row.map_err(sql_err)?);
            }
            return Ok(out);
        }
        let lower = format!("{prefix}/");
        let upper = format!("{prefix}0");
        let mut stmt = self
            .conn
            .prepare(
                "SELECT rel_path FROM files \
                 WHERE rel_path = ?1 OR (rel_path >= ?2 AND rel_path < ?3) \
                 ORDER BY rel_path",
            )
            .map_err(sql_err)?;
        let rows = stmt
            .query_map(params![prefix, lower, upper], |row| row.get::<_, String>(0))
            .map_err(sql_err)?;
        for row in rows {
            out.push(row.map_err(sql_err)?);
        }
        Ok(out)
    }

    /// Materialise the full `Snapshot` from one consistent read transaction.
    pub fn hydrate(&self) -> io::Result<Snapshot> {
        self.hydrate_with_generation().map(|(snapshot, _)| snapshot)
    }

    pub(crate) fn hydrate_with_generation(&self) -> io::Result<(Snapshot, u64)> {
        // Phase 1: Pin one WAL generation, read all raw strings and covering-index
        // edges in a tight transaction, then drop `tx` before CPU-bound JSON parsing
        // so WAL readers release their snapshot mark immediately.
        let (generation, index_id, query_scan, mut ordered, edges, sections_raw) = {
            let tx = self.conn.unchecked_transaction().map_err(sql_err)?;
            let mut generation_raw: Option<String> = None;
            let mut query_scan = None;
            let mut index_id = None;
            let mut file_hint = 0usize;
            let mut edge_hint = 0usize;
            {
                let mut stmt = tx
                    .prepare("SELECT key, value FROM meta WHERE key IN (?1, ?2, ?3, ?4, ?5)")
                    .map_err(sql_err)?;
                let rows = stmt
                    .query_map(
                        [
                            schema::META_GENERATION,
                            schema::META_FILE_COUNT,
                            schema::META_EDGE_COUNT,
                            schema::META_QUERY_SCAN,
                            schema::META_INDEX_ID,
                        ],
                        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                    )
                    .map_err(sql_err)?;
                for row in rows {
                    let (key, value) = row.map_err(sql_err)?;
                    match key.as_str() {
                        schema::META_GENERATION => generation_raw = Some(value),
                        schema::META_QUERY_SCAN => query_scan = Some(value),
                        schema::META_INDEX_ID => index_id = Some(value),
                        schema::META_FILE_COUNT => {
                            file_hint = value.parse::<usize>().unwrap_or(0);
                        }
                        schema::META_EDGE_COUNT => {
                            edge_hint = value.parse::<usize>().unwrap_or(0);
                        }
                        _ => {}
                    }
                }
            }
            let raw = generation_raw.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "snapshot store has no committed generation",
                )
            })?;
            let generation = raw.parse::<u64>().map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("snapshot store generation is not a number: {raw}"),
                )
            })?;

            // Read all persisted sections in a single scan instead of 8 queries.
            let mut sections_raw = SectionsRaw::default();
            {
                let mut stmt = tx
                    .prepare("SELECT name, payload_json FROM sections")
                    .map_err(sql_err)?;
                let rows = stmt
                    .query_map([], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })
                    .map_err(sql_err)?;
                for row in rows {
                    let (name, payload) = row.map_err(sql_err)?;
                    sections_raw.insert(&name, payload);
                }
            }
            if sections_raw.metadata.is_none() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "snapshot store is missing the metadata section",
                ));
            }

            // Merge the point-query rows with multi-root collision rows by their
            // original `ord`, so hydration returns the exact `Snapshot::files`
            // vector that was written, duplicates included.
            let mut ordered: Vec<(i64, String)> = Vec::with_capacity(file_hint);
            {
                let mut stmt = tx
                    .prepare("SELECT ord, payload_json FROM files")
                    .map_err(sql_err)?;
                let rows = stmt
                    .query_map([], |row| {
                        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                    })
                    .map_err(sql_err)?;
                for row in rows {
                    ordered.push(row.map_err(sql_err)?);
                }
                let mut stmt = tx
                    .prepare("SELECT ord, payload_json FROM overlapping_files")
                    .map_err(sql_err)?;
                let rows = stmt
                    .query_map([], |row| {
                        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                    })
                    .map_err(sql_err)?;
                for row in rows {
                    ordered.push(row.map_err(sql_err)?);
                }
            }

            // Covering-index scan over `edges_from_to(from_path, to_path, kind)`:
            // `GraphEdge` is pinned to `(from, to, label)` by
            // `graph_edge_wire_shape_is_from_to_label`, so reading the index
            // directly skips all table row lookups and `serde_json` parses.
            let mut edges = Vec::with_capacity(edge_hint);
            {
                let mut stmt = tx
                    .prepare(
                        "SELECT from_path, to_path, kind FROM edges ORDER BY from_path, to_path, kind",
                    )
                    .map_err(sql_err)?;
                let rows = stmt
                    .query_map([], |row| {
                        Ok(GraphEdge {
                            from: row.get(0)?,
                            to: row.get(1)?,
                            label: row.get(2)?,
                        })
                    })
                    .map_err(sql_err)?;
                for row in rows {
                    edges.push(row.map_err(sql_err)?);
                }
            }

            (
                generation,
                index_id,
                query_scan,
                ordered,
                edges,
                sections_raw,
            )
        };

        // Phase 2: Order by `ord`, then decode JSON payloads (in parallel for
        // non-trivial snapshots, dropping each raw JSON string immediately).
        ordered.sort_by_key(|(ord, _)| *ord);
        let mut sections_raw = sections_raw;
        let link_inputs = sections_raw
            .link_inputs
            .take()
            .map(|payload| decode(&payload))
            .transpose()?;
        let (files, sections) = decode_hydrated_payloads(ordered, sections_raw)?;

        let mut snapshot = Snapshot {
            cache_lease: Default::default(),
            metadata: sections.metadata,
            files,
            edges,
            export_index: sections.export_index,
            command_bridges: sections.command_bridges,
            event_bridges: sections.event_bridges,
            barrels: sections.barrels,
            semantic_facts: sections.semantic_facts,
            symbol_graph: sections.symbol_graph,
            scan_diagnostics: sections.scan_diagnostics,
        };
        snapshot.cache_lease.link_inputs = link_inputs.map(std::sync::Arc::new);
        snapshot.normalize_symbol_fragments();
        // An older writer can advance generation without clearing metadata
        // keys it does not know. Only the matching generation owns this tag.
        let query_scan = query_scan.and_then(|tag| {
            let (tagged_generation, id) = tag.split_once(':')?;
            (tagged_generation.parse::<u64>().ok() == Some(generation)).then(|| id.to_owned())
        });
        snapshot.bind_store_revision(
            SnapshotRevision {
                index_id,
                generation,
            },
            query_scan,
        );
        Ok((snapshot, generation))
    }
}

/// Commit `snapshot` as the next generation of `root`'s checkout store and
/// return the committed generation.
///
/// `legacy_binding` identifies the JSON publication written by the same save
/// (`None` when JSON publication is off). `metadata` overrides
/// `snapshot.metadata` with the metadata that publication's view serves
/// (canonical, rebound roots), so a store-served load is identical to the
/// JSON-served one.
///
/// The caller must hold the project write lock. Snapshots with duplicate
/// `files[].path` (multi-root scans whose relative paths collide) keep the
/// first row per path in `files` for deterministic point queries; the
/// colliding rows are preserved in `overlapping_files` so hydration loses
/// nothing.
/// Open (or create) the writer connection and bootstrap journal mode and
/// schema. Split out of [`write_snapshot`] so the writer can recover from a
/// corrupt store header by rotating the file and retrying once.
fn open_writer_connection(db_path: &Path) -> io::Result<(Connection, String)> {
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(sql_err)?;
    conn.busy_timeout(lock_budget(LockRole::Writer))
        .map_err(sql_err)?;
    let journal_mode = schema::enable_wal_or_truncate(&conn)?;
    conn.pragma_update(None, "synchronous", "NORMAL")
        .map_err(sql_err)?;
    schema::ensure_checkout_schema(&conn)?;
    Ok((conn, journal_mode))
}

#[cfg(test)]
pub(crate) fn write_snapshot(
    root: &Path,
    snapshot: &Snapshot,
    legacy_binding: Option<&str>,
    metadata: Option<&SnapshotMetadata>,
    input_key: Option<&str>,
) -> io::Result<u64> {
    write_snapshot_with_revision(root, snapshot, legacy_binding, metadata, input_key)
        .map(|revision| revision.generation)
}

pub(crate) fn write_snapshot_with_revision(
    root: &Path,
    snapshot: &Snapshot,
    legacy_binding: Option<&str>,
    metadata: Option<&SnapshotMetadata>,
    input_key: Option<&str>,
) -> io::Result<SnapshotRevision> {
    // Exhaustive destructuring: adding a `Snapshot` section is a compile
    // error here instead of a silently unpersisted field.
    let Snapshot {
        cache_lease: _,
        metadata: snapshot_metadata,
        files,
        edges,
        export_index,
        command_bridges,
        event_bridges,
        barrels,
        semantic_facts,
        symbol_graph,
        scan_diagnostics,
    } = snapshot;
    let metadata = metadata.unwrap_or(snapshot_metadata);
    crate::snapshot::validate_cache_base_for_root(root)?;
    let dir = checkout_dir(root);
    validate_cache_path_for_root(root, &dir)?;
    fs::create_dir_all(&dir)?;
    // Create the lease at publication so readers need only read access.
    lease_file(&dir)?;
    let db_path = dir.join(SNAPSHOT_DB_FILE);
    if let Ok(meta) = fs::symlink_metadata(&db_path)
        && !meta.file_type().is_file()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "refusing to write snapshot store through a non-regular file: {}",
                db_path.display()
            ),
        ));
    }

    let (mut conn, journal_mode) = match open_writer_connection(&db_path) {
        Ok(ready) => ready,
        // A corrupt store header ("file is not a database") must not brick
        // the checkout: the caller holds the exclusive project lock, the
        // store is a derived cache, and `loct scan` is its documented
        // repair path. Rotate the corrupt bytes aside for forensics and
        // recreate. Never triggered by ordinary read errors. Only the writer recovers, and only on this
        // specific corruption verdict.
        Err(err) if err.to_string().contains("is not a database") => {
            let _lease = try_checkout_retirement(&dir)?;
            let quarantined = db_path.with_extension("db.corrupt");
            for sidecar in [
                dir.join(SNAPSHOT_DB_WAL),
                dir.join(SNAPSHOT_DB_SHM),
                dir.join(format!("{SNAPSHOT_DB_FILE}-journal")),
            ] {
                match fs::remove_file(sidecar) {
                    Ok(()) => {}
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(err) => return Err(err),
                }
            }
            fs::rename(&db_path, &quarantined)?;
            eprintln!(
                "[loct] warning: snapshot store was corrupt; rebuilt it (old bytes kept at {})",
                quarantined.display()
            );
            open_writer_connection(&db_path)?
        }
        Err(err) => return Err(err),
    };

    let generation;
    let index_id;
    {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql_err)?;
        index_id = tx
            .query_row(
                "SELECT value FROM meta WHERE key = ?1",
                [schema::META_INDEX_ID],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(sql_err)?
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let previous = tx
            .query_row(
                "SELECT value FROM meta WHERE key = ?1",
                [schema::META_GENERATION],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(sql_err)?
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(0);
        generation = previous.checked_add(1).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "snapshot generation overflow")
        })?;

        // Files are upserted and only rewritten when their row changed, so a
        // watch-mode save of a mostly unchanged tree writes a small WAL.
        tx.execute_batch(
            "CREATE TEMP TABLE IF NOT EXISTS live_paths (rel_path TEXT PRIMARY KEY NOT NULL); \
             DELETE FROM live_paths; \
             DELETE FROM overlapping_files; \
             DELETE FROM edges;",
        )
        .map_err(sql_err)?;
        {
            let mut upsert_file = tx
                .prepare(
                    "INSERT INTO files (rel_path, ord, content_hash, payload_json) \
                     VALUES (?1, ?2, ?3, ?4) \
                     ON CONFLICT(rel_path) DO UPDATE SET \
                     ord = excluded.ord, \
                     content_hash = excluded.content_hash, \
                     payload_json = excluded.payload_json \
                     WHERE files.ord IS NOT excluded.ord \
                     OR files.payload_json IS NOT excluded.payload_json",
                )
                .map_err(sql_err)?;
            let mut mark_live = tx
                .prepare("INSERT INTO live_paths (rel_path) VALUES (?1)")
                .map_err(sql_err)?;
            let mut insert_overlapping = tx
                .prepare("INSERT INTO overlapping_files (ord, payload_json) VALUES (?1, ?2)")
                .map_err(sql_err)?;
            let mut seen = HashSet::with_capacity(files.len());
            for (ord, file) in files.iter().enumerate() {
                let ord = i64::try_from(ord).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData, "file index exceeds i64")
                })?;
                let payload = encode(file)?;
                if seen.insert(file.path.as_str()) {
                    upsert_file
                        .execute(params![file.path, ord, file.content_hash, payload])
                        .map_err(sql_err)?;
                    mark_live.execute([file.path.as_str()]).map_err(sql_err)?;
                } else {
                    // Distinct scan roots may both own e.g. `src/lib.rs`.
                    // Keep one deterministic point-query row and preserve
                    // every colliding record for hydration.
                    insert_overlapping
                        .execute(params![ord, payload])
                        .map_err(sql_err)?;
                }
            }
            tx.execute(
                "DELETE FROM files WHERE rel_path NOT IN (SELECT rel_path FROM live_paths)",
                [],
            )
            .map_err(sql_err)?;

            let mut insert_edge = tx
                .prepare(
                    "INSERT INTO edges (from_path, to_path, kind, payload_json) VALUES (?1, ?2, ?3, ?4)",
                )
                .map_err(sql_err)?;
            for edge in edges {
                let payload = encode(edge)?;
                insert_edge
                    .execute(params![edge.from, edge.to, edge.label, payload])
                    .map_err(sql_err)?;
            }

            let mut upsert_section = tx
                .prepare(
                    "INSERT INTO sections (name, payload_json) VALUES (?1, ?2) \
                     ON CONFLICT(name) DO UPDATE SET payload_json = excluded.payload_json \
                     WHERE sections.payload_json IS NOT excluded.payload_json",
                )
                .map_err(sql_err)?;
            let mut put = |name: &str, payload: String| -> io::Result<()> {
                upsert_section
                    .execute(params![name, payload])
                    .map(|_| ())
                    .map_err(sql_err)
            };
            put(schema::SECTION_METADATA, encode(metadata)?)?;
            put(schema::SECTION_EXPORT_INDEX, encode(export_index)?)?;
            put(schema::SECTION_COMMAND_BRIDGES, encode(command_bridges)?)?;
            put(schema::SECTION_EVENT_BRIDGES, encode(event_bridges)?)?;
            put(schema::SECTION_BARRELS, encode(barrels)?)?;
            let optional = [
                (
                    schema::SECTION_LINK_INPUTS,
                    snapshot
                        .cache_lease
                        .link_inputs
                        .as_deref()
                        .map(encode)
                        .transpose()?,
                ),
                (
                    schema::SECTION_SEMANTIC_FACTS,
                    semantic_facts.as_ref().map(encode).transpose()?,
                ),
                (
                    schema::SECTION_SYMBOL_GRAPH,
                    symbol_graph.as_ref().map(encode).transpose()?,
                ),
                (
                    schema::SECTION_SCAN_DIAGNOSTICS,
                    scan_diagnostics.as_ref().map(encode).transpose()?,
                ),
            ];
            for (name, payload) in optional {
                match payload {
                    Some(payload) => put(name, payload)?,
                    None => {
                        tx.execute("DELETE FROM sections WHERE name = ?1", [name])
                            .map_err(sql_err)?;
                    }
                }
            }

            let written_at = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            // A key certifies exactly this generation. Imports, legacy mirrors
            // and scans without verified inputs must clear any previous key.
            let meta_rows = [
                (
                    schema::META_INPUT_KEY,
                    input_key.unwrap_or_default().to_owned(),
                ),
                (schema::META_GENERATION, generation.to_string()),
                (schema::META_INDEX_ID, index_id.clone()),
                (
                    schema::META_QUERY_SCAN,
                    snapshot
                        .query_scan_id()
                        .map_or_else(String::new, |id| format!("{generation}:{id}")),
                ),
                (schema::META_SCHEMA_VERSION, metadata.schema_version.clone()),
                (
                    schema::META_ANALYSIS_GENERATION,
                    metadata.analysis_generation.clone(),
                ),
                (
                    schema::META_ROOT,
                    crate::snapshot::cache_key_root(root).display().to_string(),
                ),
                (
                    schema::META_CHECKOUT_ID,
                    crate::snapshot::project_cache_id(root),
                ),
                (
                    schema::META_SCAN_ID,
                    metadata.git_scan_id.clone().unwrap_or_default(),
                ),
                (
                    schema::META_GIT_COMMIT,
                    metadata.git_commit.clone().unwrap_or_default(),
                ),
                (schema::META_GENERATED_AT, metadata.generated_at.clone()),
                (schema::META_WRITTEN_AT_UNIX, written_at.to_string()),
                (schema::META_WRITER_PID, std::process::id().to_string()),
                (schema::META_JOURNAL_MODE, journal_mode.clone()),
                (schema::META_FILE_COUNT, files.len().to_string()),
                (schema::META_EDGE_COUNT, edges.len().to_string()),
                (
                    schema::META_LEGACY_PAYLOAD_SHA256,
                    legacy_binding.unwrap_or_default().to_string(),
                ),
            ];
            let mut upsert = tx
                .prepare(
                    "INSERT INTO meta (key, value) VALUES (?1, ?2) \
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                )
                .map_err(sql_err)?;
            for (key, value) in &meta_rows {
                upsert.execute(params![key, value]).map_err(sql_err)?;
            }
        }
        tx.commit().map_err(sql_err)?;
    }

    // Keep the WAL bounded after large scans. Best-effort: an active reader
    // may pin frames, in which case SQLite checkpoints what it can.
    if journal_mode == "wal" {
        let _ = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
    }
    // After the transaction commits, marker cleanup is best effort. A failure
    // here must not invalidate committed data or trigger a new generation.
    match fs::remove_file(dir.join(INVALID_MARKER)) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => {
            eprintln!(
                "[loct] warning: snapshot store committed generation {generation} but its                  invalid marker could not be cleared ({err}); the store stays hidden until                  the next successful save"
            );
        }
    }
    Ok(SnapshotRevision {
        index_id: Some(index_id),
        generation,
    })
}

/// Refuse to proceed when `root`'s `snapshot database` exists, is not hidden by an
/// invalid marker, and was written by a newer loctree (schema `user_version`
/// above this build). DB-first loads call this after [`CheckoutStore::
/// open_read_only`] reports "absent", so a newer store is an explicit error
/// instead of a silent downgrade to an older legacy JSON publication.
pub(crate) fn refuse_newer_schema_store(root: &Path) -> io::Result<()> {
    let db_path = checkout_db_path(root);
    validate_cache_path_for_root(root, &db_path)?;
    match fs::symlink_metadata(&db_path) {
        Ok(meta) if meta.file_type().is_file() => {}
        _ => return Ok(()),
    }
    if db_path.with_file_name(INVALID_MARKER).exists() {
        return Ok(());
    }
    let Ok((conn, _lease)) = open_reader_connection(&db_path) else {
        // Unreadable here means open_read_only already surfaced the error
        // path; absence of a verdict must not block the legacy fallback.
        return Ok(());
    };
    let version = schema::user_version(&conn)?;
    if version > schema::CHECKOUT_SCHEMA_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "snapshot store {} uses schema v{version}, newer than this loctree \
                 (v{}); upgrade loctree or re-run `loct scan` with this build",
                db_path.display(),
                schema::CHECKOUT_SCHEMA_VERSION
            ),
        ));
    }
    Ok(())
}

/// Input key captured at scan time (`snapshot::store::input_key`), recorded
/// by the DB-first save so a later commit without content drift can rebind
/// HEAD instead of rescanning. `None` when no committed store exists or no
/// key was recorded.
pub(crate) fn stored_input_key(root: &Path) -> io::Result<Option<String>> {
    let Some(store) = CheckoutStore::open_read_only(root)? else {
        return Ok(None);
    };
    Ok(store
        .meta(schema::META_INPUT_KEY)?
        .filter(|value| !value.is_empty()))
}

/// Rebind the committed generation to a new git HEAD after a proven
/// no-content-drift commit (DB-first `reuse_input`). Rewrites the metadata
/// section and the provenance meta rows in one transaction; the generation
/// is untouched because the analyzed facts did not change.
pub(crate) fn rebind_git_context(root: &Path, metadata: &SnapshotMetadata) -> io::Result<()> {
    let db_path = checkout_db_path(root);
    validate_cache_path_for_root(root, &db_path)?;
    let (mut conn, _journal_mode) = open_writer_connection(&db_path)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql_err)?;
    let payload = serde_json::to_string(metadata).map_err(io::Error::other)?;
    tx.execute(
        "INSERT INTO sections (name, payload_json) VALUES (?1, ?2) \
         ON CONFLICT(name) DO UPDATE SET payload_json = excluded.payload_json",
        params![schema::SECTION_METADATA, payload],
    )
    .map_err(sql_err)?;
    let provenance = [
        (
            schema::META_SCAN_ID,
            metadata.git_scan_id.clone().unwrap_or_default(),
        ),
        (
            schema::META_GIT_COMMIT,
            metadata.git_commit.clone().unwrap_or_default(),
        ),
        (schema::META_GENERATED_AT, metadata.generated_at.clone()),
    ];
    for (key, value) in provenance {
        tx.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )
        .map_err(sql_err)?;
    }
    tx.commit().map_err(sql_err)
}

/// Hide an existing store from readers after a save could not refresh it.
/// Writes a marker file instead of unlinking `snapshot database`/`-wal`/`-shm`:
/// unlinking a live WAL database under concurrent readers is unsafe.
pub(crate) fn invalidate(root: &Path) -> io::Result<()> {
    let dir = checkout_dir(root);
    if !dir.join(SNAPSHOT_DB_FILE).exists() {
        return Ok(());
    }
    fs::write(
        dir.join(INVALID_MARKER),
        format!("pid={}\n", std::process::id()),
    )
}

fn open_reader_connection(db_path: &Path) -> io::Result<(Connection, Option<CheckoutLease>)> {
    let dir = db_path
        .parent()
        .ok_or_else(|| io::Error::other("missing checkout bucket"))?;
    let path = dir.with_extension("v15.lease");
    // Lease path derives from the internal checkout bucket of the cache, not from input.
    // nosemgrep: rust.actix.path-traversal.tainted-path.tainted-path
    let lease = match fs::File::open(&path) {
        Ok(file) => file,
        // A store published before leases were introduced.
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            if let Some(conn) = schema::open_immutable_if_readonly(db_path)? {
                configure_reader_connection(&conn);
                return Ok((conn, None));
            }
            lease_file(dir)?
        }
        Err(err) => return Err(err),
    };
    crate::snapshot::lock_file_bounded(&lease, &path, true, LockRole::Reader)?;
    let lease = CheckoutLease(lease);
    let budget = lock_budget(LockRole::Reader);
    if let Ok(conn) = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) {
        conn.busy_timeout(budget).map_err(sql_err)?;
        configure_reader_connection(&conn);
        // Probe now: a read-only WAL handle can fail at the first read when
        // it cannot create the `-shm` index (SQLite >= 3.22 needs the files
        // to exist or be creatable).
        if schema::user_version(&conn).is_ok() {
            return Ok((conn, Some(lease)));
        }
    }
    if let Some(conn) = schema::open_immutable_if_readonly(db_path)? {
        configure_reader_connection(&conn);
        return Ok((conn, Some(lease)));
    }
    // Fallback: open the existing file read-write (never CREATE) and pin it
    // to `query_only`, so this handle still cannot modify the store.
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(sql_err)?;
    conn.busy_timeout(budget).map_err(sql_err)?;
    conn.pragma_update(None, "query_only", true)
        .map_err(sql_err)?;
    configure_reader_connection(&conn);
    Ok((conn, Some(lease)))
}

fn configure_reader_connection(conn: &Connection) {
    // 64 MiB page cache + memory temp store avoid overflow-page cache misses
    // on 200-800 MiB checkout stores.
    let _ = conn.pragma_update(None, "cache_size", -65536i64);
    let _ = conn.pragma_update(None, "temp_store", "MEMORY");
}

#[derive(Default)]
struct SectionsRaw {
    metadata: Option<String>,
    export_index: Option<String>,
    command_bridges: Option<String>,
    event_bridges: Option<String>,
    barrels: Option<String>,
    semantic_facts: Option<String>,
    symbol_graph: Option<String>,
    scan_diagnostics: Option<String>,
    link_inputs: Option<String>,
}

impl SectionsRaw {
    fn insert(&mut self, name: &str, payload: String) {
        match name {
            schema::SECTION_METADATA => self.metadata = Some(payload),
            schema::SECTION_EXPORT_INDEX => self.export_index = Some(payload),
            schema::SECTION_COMMAND_BRIDGES => self.command_bridges = Some(payload),
            schema::SECTION_EVENT_BRIDGES => self.event_bridges = Some(payload),
            schema::SECTION_BARRELS => self.barrels = Some(payload),
            schema::SECTION_SEMANTIC_FACTS => self.semantic_facts = Some(payload),
            schema::SECTION_SYMBOL_GRAPH => self.symbol_graph = Some(payload),
            schema::SECTION_LINK_INPUTS => self.link_inputs = Some(payload),
            schema::SECTION_SCAN_DIAGNOSTICS => self.scan_diagnostics = Some(payload),
            _ => {}
        }
    }

    fn total_bytes(&self) -> usize {
        self.metadata.as_ref().map_or(0, String::len)
            + self.export_index.as_ref().map_or(0, String::len)
            + self.command_bridges.as_ref().map_or(0, String::len)
            + self.event_bridges.as_ref().map_or(0, String::len)
            + self.barrels.as_ref().map_or(0, String::len)
            + self.semantic_facts.as_ref().map_or(0, String::len)
            + self.symbol_graph.as_ref().map_or(0, String::len)
            + self.scan_diagnostics.as_ref().map_or(0, String::len)
    }
}

struct SectionsDecoded {
    metadata: SnapshotMetadata,
    export_index: HashMap<String, Vec<String>>,
    command_bridges: Vec<CommandBridge>,
    event_bridges: Vec<EventBridge>,
    barrels: Vec<BarrelFile>,
    semantic_facts: Option<SemanticFacts>,
    symbol_graph: Option<SymbolGraph>,
    scan_diagnostics: Option<GatherDiagnostics>,
}

#[derive(Clone, Copy)]
enum SectionKind {
    ExportIndex,
    CommandBridges,
    EventBridges,
    Barrels,
    SemanticFacts,
    SymbolGraph,
    ScanDiagnostics,
}

enum DecodedSection {
    ExportIndex(HashMap<String, Vec<String>>),
    CommandBridges(Vec<CommandBridge>),
    EventBridges(Vec<EventBridge>),
    Barrels(Vec<BarrelFile>),
    SemanticFacts(SemanticFacts),
    SymbolGraph(SymbolGraph),
    ScanDiagnostics(GatherDiagnostics),
}

const PARALLEL_HYDRATE_THRESHOLD_BYTES: usize = 256 * 1024;
const FILE_BATCH_MAX_ITEMS: usize = 16;
const FILE_BATCH_MAX_BYTES: usize = 128 * 1024;

fn decode_hydrated_payloads(
    ordered: Vec<(i64, String)>,
    mut sections_raw: SectionsRaw,
) -> io::Result<(Vec<FileAnalysis>, SectionsDecoded)> {
    let metadata_json = sections_raw.metadata.take().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "snapshot store is missing the metadata section",
        )
    })?;
    let metadata = decode::<SnapshotMetadata>(&metadata_json)?;
    drop(metadata_json);

    let file_bytes: usize = ordered.iter().map(|(_, p)| p.len()).sum();
    let total_bytes = file_bytes + sections_raw.total_bytes();
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(16);

    if workers <= 1 || total_bytes < PARALLEL_HYDRATE_THRESHOLD_BYTES {
        let mut files = Vec::with_capacity(ordered.len());
        for (_, payload) in ordered {
            files.push(decode::<FileAnalysis>(&payload)?);
        }
        let decoded_sections = SectionsDecoded {
            metadata,
            export_index: sections_raw
                .export_index
                .map(|s| decode(&s))
                .transpose()?
                .unwrap_or_default(),
            command_bridges: sections_raw
                .command_bridges
                .map(|s| decode(&s))
                .transpose()?
                .unwrap_or_default(),
            event_bridges: sections_raw
                .event_bridges
                .map(|s| decode(&s))
                .transpose()?
                .unwrap_or_default(),
            barrels: sections_raw
                .barrels
                .map(|s| decode(&s))
                .transpose()?
                .unwrap_or_default(),
            semantic_facts: sections_raw
                .semantic_facts
                .map(|s| decode(&s))
                .transpose()?,
            symbol_graph: sections_raw.symbol_graph.map(|s| decode(&s)).transpose()?,
            scan_diagnostics: sections_raw
                .scan_diagnostics
                .map(|s| decode(&s))
                .transpose()?,
        };
        return Ok((files, decoded_sections));
    }

    let total_files = ordered.len();
    // Schedule largest payloads first (LPT) so multi-MB files and `symbol_graph`
    // start immediately on dedicated threads while workers drain small rows.
    let mut section_jobs: Vec<(SectionKind, String)> = [
        (SectionKind::ExportIndex, sections_raw.export_index),
        (SectionKind::CommandBridges, sections_raw.command_bridges),
        (SectionKind::EventBridges, sections_raw.event_bridges),
        (SectionKind::Barrels, sections_raw.barrels),
        (SectionKind::SemanticFacts, sections_raw.semantic_facts),
        (SectionKind::SymbolGraph, sections_raw.symbol_graph),
        (SectionKind::ScanDiagnostics, sections_raw.scan_diagnostics),
    ]
    .into_iter()
    .filter_map(|(kind, raw)| raw.map(|s| (kind, s)))
    .collect();
    section_jobs.sort_by_key(|(_, payload)| payload.len());

    let mut file_jobs: Vec<(usize, String)> = ordered
        .into_iter()
        .enumerate()
        .map(|(idx, (_, payload))| (idx, payload))
        .collect();
    file_jobs.sort_by_key(|(_, payload)| payload.len());

    let section_queue = Mutex::new(section_jobs);
    let file_queue = Mutex::new(file_jobs);
    let first_error: Mutex<Option<io::Error>> = Mutex::new(None);

    let (file_chunks, section_results) = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                scope.spawn(|| -> (Vec<(usize, FileAnalysis)>, Vec<DecodedSection>) {
                    let mut local_files = Vec::new();
                    let mut local_sections = Vec::new();
                    let mut batch: Vec<(usize, String)> = Vec::with_capacity(FILE_BATCH_MAX_ITEMS);

                    loop {
                        if first_error.lock().map(|g| g.is_some()).unwrap_or(true) {
                            break;
                        }

                        // Drain largest sections first so huge `symbol_graph` blobs
                        // run in parallel with `files`.
                        let next_section = {
                            let Ok(mut guard) = section_queue.lock() else {
                                break;
                            };
                            guard.pop()
                        };
                        if let Some((kind, raw)) = next_section {
                            let decoded = match kind {
                                SectionKind::ExportIndex => {
                                    decode(&raw).map(DecodedSection::ExportIndex)
                                }
                                SectionKind::CommandBridges => {
                                    decode(&raw).map(DecodedSection::CommandBridges)
                                }
                                SectionKind::EventBridges => {
                                    decode(&raw).map(DecodedSection::EventBridges)
                                }
                                SectionKind::Barrels => decode(&raw).map(DecodedSection::Barrels),
                                SectionKind::SemanticFacts => {
                                    decode(&raw).map(DecodedSection::SemanticFacts)
                                }
                                SectionKind::SymbolGraph => {
                                    decode(&raw).map(DecodedSection::SymbolGraph)
                                }
                                SectionKind::ScanDiagnostics => {
                                    decode(&raw).map(DecodedSection::ScanDiagnostics)
                                }
                            };
                            drop(raw);
                            match decoded {
                                Ok(item) => local_sections.push(item),
                                Err(err) => {
                                    if let Ok(mut err_guard) = first_error.lock()
                                        && err_guard.is_none()
                                    {
                                        *err_guard = Some(err);
                                    }
                                    break;
                                }
                            }
                            continue;
                        }

                        batch.clear();
                        {
                            let Ok(mut guard) = file_queue.lock() else {
                                break;
                            };
                            let mut batch_bytes = 0usize;
                            while batch.len() < FILE_BATCH_MAX_ITEMS {
                                let Some(item) = guard.pop() else {
                                    break;
                                };
                                batch_bytes += item.1.len();
                                batch.push(item);
                                if batch_bytes >= FILE_BATCH_MAX_BYTES {
                                    break;
                                }
                            }
                        }
                        if batch.is_empty() {
                            break;
                        }

                        for (idx, raw) in batch.drain(..) {
                            let parsed = decode::<FileAnalysis>(&raw);
                            drop(raw);
                            match parsed {
                                Ok(fa) => local_files.push((idx, fa)),
                                Err(err) => {
                                    if let Ok(mut err_guard) = first_error.lock()
                                        && err_guard.is_none()
                                    {
                                        *err_guard = Some(err);
                                    }
                                    return (local_files, local_sections);
                                }
                            }
                        }
                    }

                    (local_files, local_sections)
                })
            })
            .collect();

        let mut all_files = Vec::with_capacity(workers);
        let mut all_sections = Vec::new();
        for handle in handles {
            if let Ok((f, s)) = handle.join() {
                all_files.push(f);
                all_sections.extend(s);
            }
        }
        (all_files, all_sections)
    });

    if let Some(err) = first_error
        .into_inner()
        .map_err(|_| io::Error::other("hydration worker lock poisoned"))?
    {
        return Err(err);
    }

    let mut ordered_slots: Vec<Option<FileAnalysis>> = vec![None; total_files];
    for chunk in file_chunks {
        for (idx, fa) in chunk {
            ordered_slots[idx] = Some(fa);
        }
    }
    let mut files = Vec::with_capacity(total_files);
    for slot in ordered_slots {
        files.push(slot.ok_or_else(|| io::Error::other("missing hydrated file slot"))?);
    }

    let mut decoded_sections = SectionsDecoded {
        metadata,
        export_index: HashMap::new(),
        command_bridges: Vec::new(),
        event_bridges: Vec::new(),
        barrels: Vec::new(),
        semantic_facts: None,
        symbol_graph: None,
        scan_diagnostics: None,
    };
    for sec in section_results {
        match sec {
            DecodedSection::ExportIndex(v) => decoded_sections.export_index = v,
            DecodedSection::CommandBridges(v) => decoded_sections.command_bridges = v,
            DecodedSection::EventBridges(v) => decoded_sections.event_bridges = v,
            DecodedSection::Barrels(v) => decoded_sections.barrels = v,
            DecodedSection::SemanticFacts(v) => decoded_sections.semantic_facts = Some(v),
            DecodedSection::SymbolGraph(v) => decoded_sections.symbol_graph = Some(v),
            DecodedSection::ScanDiagnostics(v) => decoded_sections.scan_diagnostics = Some(v),
        }
    }

    Ok((files, decoded_sections))
}

fn head_differs(root: &Path, recorded: &str) -> bool {
    if let Ok(repo) = crate::git::GitRepo::discover(root)
        && let Ok(head) = repo.head_commit()
    {
        return !(head.starts_with(recorded) || recorded.starts_with(&head));
    }
    false
}

pub(crate) fn normalize_rel(rel: &str) -> String {
    let rel = rel.replace('\\', "/");
    let mut rel = rel.as_str();
    while let Some(rest) = rel.strip_prefix("./") {
        rel = rest;
    }
    rel.to_string()
}

fn section<T: DeserializeOwned>(conn: &Connection, name: &str) -> io::Result<Option<T>> {
    let mut stmt = conn
        .prepare("SELECT payload_json FROM sections WHERE name = ?1")
        .map_err(sql_err)?;
    let payload = stmt
        .query_row([name], |row| row.get::<_, String>(0))
        .optional()
        .map_err(sql_err)?;
    payload.map(|json| decode::<T>(&json)).transpose()
}

fn encode<T: Serialize + ?Sized>(value: &T) -> io::Result<String> {
    serde_json::to_string(value).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

fn decode<T: DeserializeOwned>(json: &str) -> io::Result<T> {
    serde_json::from_str(json).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

fn inspect_via_conn(
    db_path: &Path,
    opened: Option<(Connection, Option<CheckoutLease>)>,
) -> StoreInspection {
    match fs::symlink_metadata(db_path) {
        Ok(meta) if meta.file_type().is_file() => {}
        Ok(_) => {
            return StoreInspection::Corrupt(format!(
                "snapshot store is not a regular file: {}",
                db_path.display()
            ));
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => return StoreInspection::Absent,
        Err(err) => {
            return StoreInspection::Corrupt(format!("cannot stat {}: {err}", db_path.display()));
        }
    }
    if db_path.with_file_name(INVALID_MARKER).exists() {
        return StoreInspection::Absent;
    }
    let Some((conn, _lease)) = opened else {
        let Err(err) = open_reader_connection(db_path) else {
            return StoreInspection::Corrupt("db open failed".to_string());
        };
        return StoreInspection::Corrupt(format!("db open failed: {err}"));
    };
    let version = match schema::user_version(&conn) {
        Ok(version) => version,
        Err(err) => return StoreInspection::Corrupt(format!("schema check failed: {err}")),
    };
    if version == 0 {
        return StoreInspection::Corrupt(
            "snapshot database has uninitialized schema (user_version=0)".to_string(),
        );
    }
    if version > schema::CHECKOUT_SCHEMA_VERSION {
        return StoreInspection::Corrupt(format!(
            "snapshot database schema v{version} is newer than supported v{}",
            schema::CHECKOUT_SCHEMA_VERSION
        ));
    }
    let gen_raw = match conn
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            [schema::META_GENERATION],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(sql_err)
    {
        Ok(Some(raw)) => raw,
        Ok(None) => {
            return StoreInspection::Corrupt(
                "snapshot database has no committed generation".to_string(),
            );
        }
        Err(err) => {
            return StoreInspection::Corrupt(format!("generation check failed: {err}"));
        }
    };
    if let Err(err) = gen_raw.parse::<u64>() {
        return StoreInspection::Corrupt(format!("invalid generation: {err}"));
    }
    match section::<SnapshotMetadata>(&conn, schema::SECTION_METADATA) {
        Ok(Some(metadata)) => StoreInspection::Healthy {
            metadata: Box::new(metadata),
        },
        Ok(None) => {
            StoreInspection::Corrupt("snapshot store is missing the metadata section".to_string())
        }
        Err(err) => StoreInspection::Corrupt(format!("metadata read failed: {err}")),
    }
}

/// Blob-seed keys referenced by a checkout's `snapshot database`.
#[derive(Debug, Default)]
pub(crate) struct CheckoutBlobRefs {
    pub(crate) analysis_generation: Option<String>,
    pub(crate) files: HashSet<(String, String)>,
}

/// Read `(rel_path, content_hash)` pairs and `analysis_generation` from a
/// current or retired checkout without acquiring a checkout lease.
pub(crate) fn read_blob_refs_readonly_at(db_path: &Path) -> io::Result<Option<CheckoutBlobRefs>> {
    let mut marker = db_path.as_os_str().to_owned();
    marker.push(".invalid");
    if Path::new(&marker).try_exists()? {
        return Ok(None);
    }
    let Some(conn) = schema::open_readonly_for_inspection(db_path)? else {
        return Ok(None);
    };
    let version = schema::user_version(&conn)?;
    if version == 0 || version > schema::CHECKOUT_SCHEMA_VERSION {
        return Ok(None);
    }
    let has_gen: Option<String> = conn
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            [schema::META_GENERATION],
            |row| row.get(0),
        )
        .optional()
        .map_err(sql_err)?;
    if has_gen.is_none() {
        return Ok(None);
    }
    let analysis_generation = conn
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            [schema::META_ANALYSIS_GENERATION],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(sql_err)?
        .filter(|value| !value.trim().is_empty());

    let mut stmt = conn
        .prepare("SELECT rel_path, content_hash FROM files WHERE content_hash != ''")
        .map_err(sql_err)?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(sql_err)?;
    let mut files = HashSet::new();
    for row in rows {
        files.insert(row.map_err(sql_err)?);
    }
    Ok(Some(CheckoutBlobRefs {
        analysis_generation,
        files,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::{BarrelFile, CommandBridge};

    use crate::snapshot::test_env::isolated_cache;

    fn file(path: &str, hash: &str) -> FileAnalysis {
        FileAnalysis {
            path: path.to_string(),
            content_hash: hash.to_string(),
            loc: 3,
            language: "rs".to_string(),
            ..Default::default()
        }
    }

    fn sample(root: &Path) -> Snapshot {
        let mut snapshot = Snapshot::new(vec![root.display().to_string()]);
        snapshot.files = vec![
            file("src/main.rs", "aa"),
            file("src/foo/mod.rs", "bb"),
            file("src/foobar.rs", "cc"),
            file("src/foo/deep/x.rs", "dd"),
        ];
        snapshot.edges = vec![
            GraphEdge {
                from: "src/main.rs".into(),
                to: "src/foo/mod.rs".into(),
                label: "import".into(),
            },
            GraphEdge {
                from: "src/foobar.rs".into(),
                to: "src/foo/mod.rs".into(),
                label: "import".into(),
            },
            GraphEdge {
                from: "src/main.rs".into(),
                to: "src/foobar.rs".into(),
                label: "import".into(),
            },
        ];
        snapshot
            .export_index
            .insert("Foo".into(), vec!["src/foo/mod.rs".into()]);
        snapshot.command_bridges.push(CommandBridge {
            name: "cmd".into(),
            frontend_calls: vec![("src/main.rs".into(), 1)],
            backend_handler: None,
            has_handler: false,
            is_called: true,
        });
        snapshot.barrels.push(BarrelFile {
            path: "src/foo/mod.rs".into(),
            module_id: "foo".into(),
            reexport_count: 1,
            targets: vec!["src/foo/deep/x.rs".into()],
        });
        snapshot
    }

    /// `try_clone` stands in for the copy a starting program holds.
    #[test]
    fn a_released_lease_is_free_while_a_copy_of_its_file_is_open() {
        let temp = tempfile::TempDir::new().unwrap();
        let dir = temp.path().join("checkout");
        let lease = try_checkout_retirement(&dir).unwrap();
        let copy = lease.0.try_clone().unwrap();
        assert!(
            try_checkout_retirement(&dir).is_err(),
            "one owner at a time"
        );
        drop(lease);
        drop(try_checkout_retirement(&dir).expect("free after release"));

        let probed = lease_file(&dir).unwrap();
        let second_copy = probed.try_clone().unwrap();
        assert!(crate::snapshot::store::lock_is_free(&probed).unwrap());
        drop(probed);
        drop(try_checkout_retirement(&dir).expect("free after a probe"));
        drop((copy, second_copy));
    }

    #[test]
    fn graph_edge_wire_shape_is_from_to_label() {
        // Point queries rebuild `GraphEdge` from the indexed columns; this
        // pins that the struct carries nothing else.
        let edge = GraphEdge {
            from: "a".into(),
            to: "b".into(),
            label: "c".into(),
        };
        let value = serde_json::to_value(&edge).unwrap();
        let keys: Vec<_> = value.as_object().unwrap().keys().cloned().collect();
        assert_eq!(keys, vec!["from", "label", "to"]);
    }

    #[test]
    fn missing_store_is_absent_not_an_error() {
        let (_cache, _guard) = isolated_cache();
        let root = tempfile::TempDir::new().unwrap();
        assert!(
            CheckoutStore::open_read_only(root.path())
                .unwrap()
                .is_none()
        );
        let status = CheckoutStore::status(root.path()).unwrap();
        assert!(!status.exists);
        assert!(status.stale);
        assert_eq!(status.generation, 0);
    }

    #[test]
    fn legacy_fragment_rows_load_without_duplicate_graph_and_resave_deduplicated() {
        let (_cache_dir, _cache_guard) = isolated_cache();
        let root = tempfile::TempDir::new().expect("legacy snapshot fixture");
        let legacy_file = crate::analyzer::c_family_syntax::analyze_c_family_file(
            "struct Legacy { func work() {} }",
            "Legacy.swift".into(),
            "swift",
        );
        let mut snapshot = Snapshot::new(vec![root.path().display().to_string()]);
        snapshot.files.push(legacy_file.clone());
        snapshot.normalize_symbol_fragments();
        snapshot.save(root.path()).expect("legacy snapshot fixture");
        let db_path = checkout_db_path(root.path());
        // Model the pre-dedup writer's bytes without using the new save path.
        let conn = Connection::open(&db_path).expect("legacy snapshot fixture");
        conn.execute(
            "UPDATE files SET payload_json = ?1 WHERE rel_path = 'Legacy.swift'",
            [serde_json::to_string(&legacy_file).expect("legacy snapshot fixture")],
        )
        .expect("legacy snapshot fixture");
        drop(conn);
        let store = CheckoutStore::open_read_only(root.path())
            .expect("legacy snapshot fixture")
            .expect("legacy snapshot fixture");
        let loaded = store.hydrate().expect("legacy snapshot fixture");
        assert!(loaded.files[0].symbol_fragment.is_none());
        assert!(!loaded.files[0].swift_type_owners.is_empty());
        assert_eq!(loaded.symbol_graph, snapshot.symbol_graph);
        drop(store);
        loaded.save(root.path()).expect("legacy snapshot fixture");
        let conn = Connection::open(&db_path).expect("legacy snapshot fixture");
        let payload: String = conn
            .query_row(
                "SELECT payload_json FROM files WHERE rel_path = 'Legacy.swift'",
                [],
                |row| row.get(0),
            )
            .expect("legacy snapshot fixture");
        assert!(
            serde_json::from_str::<serde_json::Value>(&payload)
                .expect("legacy snapshot fixture")
                .get("symbol_fragment")
                .is_none()
        );
    }

    #[test]
    fn write_then_point_query_and_hydrate_roundtrip() {
        let (_cache, _guard) = isolated_cache();
        let root = tempfile::TempDir::new().unwrap();
        let snapshot = sample(root.path());

        assert_eq!(
            write_snapshot(root.path(), &snapshot, None, None, None).unwrap(),
            1
        );
        let db_path = checkout_db_path(root.path());
        assert!(db_path.ends_with(SNAPSHOT_DB_FILE));
        assert!(db_path.starts_with(checkout_dir(root.path())));

        let store = CheckoutStore::open_read_only(root.path())
            .unwrap()
            .expect("store");
        assert_eq!(store.generation().unwrap(), 1);
        assert_eq!(
            store.file("./src/main.rs").unwrap().unwrap().content_hash,
            "aa"
        );
        assert!(store.file("src/missing.rs").unwrap().is_none());

        let importers = store.importers("src/foo/mod.rs").unwrap();
        let from: Vec<_> = importers.iter().map(|e| e.from.as_str()).collect();
        assert_eq!(from, vec!["src/foobar.rs", "src/main.rs"]);
        let deps = store.dependencies("src/main.rs").unwrap();
        let to: Vec<_> = deps.iter().map(|e| e.to.as_str()).collect();
        assert_eq!(to, vec!["src/foo/mod.rs", "src/foobar.rs"]);

        // Segment-bounded prefix: `src/foo` never matches `src/foobar.rs`.
        assert_eq!(
            store.files_under("src/foo/").unwrap(),
            vec!["src/foo/deep/x.rs", "src/foo/mod.rs"]
        );
        assert_eq!(store.files_under("").unwrap().len(), 4);

        let hydrated = store.hydrate().unwrap();
        assert_eq!(
            serde_json::to_value(&hydrated).unwrap(),
            serde_json::to_value(&snapshot).unwrap(),
            "hydration must be lossless"
        );
        drop(store);

        assert_eq!(
            write_snapshot(root.path(), &snapshot, None, None, None).unwrap(),
            2,
            "generation is monotonic"
        );
        let status = CheckoutStore::status(root.path()).unwrap();
        assert!(status.exists);
        assert_eq!(status.generation, 2);
        assert!(status.journal_mode.is_some());
    }

    #[test]
    fn legacy_json_binding_is_recorded_per_generation() {
        let (_cache, _guard) = isolated_cache();
        let root = tempfile::TempDir::new().unwrap();
        let snapshot = sample(root.path());
        write_snapshot(root.path(), &snapshot, Some("feedface"), None, None).unwrap();
        let store = CheckoutStore::open_read_only(root.path()).unwrap().unwrap();
        assert_eq!(
            store.legacy_payload_sha256().unwrap().as_deref(),
            Some("feedface")
        );
        drop(store);
        write_snapshot(root.path(), &snapshot, None, None, None).unwrap();
        let store = CheckoutStore::open_read_only(root.path()).unwrap().unwrap();
        assert_eq!(store.legacy_payload_sha256().unwrap(), None);
    }

    #[test]
    fn next_generation_drops_removed_files_and_reorders() {
        let (_cache, _guard) = isolated_cache();
        let root = tempfile::TempDir::new().unwrap();
        let mut snapshot = sample(root.path());
        write_snapshot(root.path(), &snapshot, None, None, None).unwrap();
        snapshot.files.retain(|f| f.path != "src/foobar.rs");
        snapshot.files.reverse();
        snapshot.semantic_facts = None;
        write_snapshot(root.path(), &snapshot, None, None, None).unwrap();
        let store = CheckoutStore::open_read_only(root.path()).unwrap().unwrap();
        assert!(store.file("src/foobar.rs").unwrap().is_none());
        let hydrated = store.hydrate().unwrap();
        let order: Vec<_> = hydrated.files.iter().map(|f| f.path.clone()).collect();
        let expected: Vec<_> = snapshot.files.iter().map(|f| f.path.clone()).collect();
        assert_eq!(order, expected, "hydration follows the latest scan order");
    }

    #[test]
    fn multi_root_duplicate_paths_are_persisted_and_hydrated() {
        // Two scan roots may both own `src/main.rs`. The write must succeed,
        // point queries must serve the first (deterministic) row, and
        // hydration must return every record in the original order.
        let (_cache, _guard) = isolated_cache();
        let root = tempfile::TempDir::new().unwrap();
        let mut snapshot = sample(root.path());
        snapshot.files.push(file("src/main.rs", "zz"));
        write_snapshot(root.path(), &snapshot, None, None, None).unwrap();

        let store = CheckoutStore::open_read_only(root.path())
            .unwrap()
            .expect("store exists after a multi-root write");
        let primary = store.file("src/main.rs").unwrap().expect("point query");
        assert_eq!(primary.content_hash, "aa", "first row wins point queries");

        let hydrated = store.hydrate().unwrap();
        assert_eq!(hydrated.files.len(), snapshot.files.len());
        let pairs: Vec<_> = hydrated
            .files
            .iter()
            .map(|f| (f.path.as_str(), f.content_hash.as_str()))
            .collect();
        let expected: Vec<_> = snapshot
            .files
            .iter()
            .map(|f| (f.path.as_str(), f.content_hash.as_str()))
            .collect();
        assert_eq!(pairs, expected, "collisions survive hydration in order");

        // A rescan without the collision clears the overflow rows.
        let next = sample(root.path());
        write_snapshot(root.path(), &next, None, None, None).unwrap();
        let store = CheckoutStore::open_read_only(root.path()).unwrap().unwrap();
        assert_eq!(store.hydrate().unwrap().files.len(), next.files.len());
    }

    #[test]
    fn invalid_marker_hides_store_until_next_successful_write() {
        let (_cache, _guard) = isolated_cache();
        let root = tempfile::TempDir::new().unwrap();
        let snapshot = sample(root.path());
        write_snapshot(root.path(), &snapshot, None, None, None).unwrap();
        invalidate(root.path()).unwrap();
        assert!(
            CheckoutStore::open_read_only(root.path())
                .unwrap()
                .is_none()
        );
        write_snapshot(root.path(), &snapshot, None, None, None).unwrap();
        assert!(
            CheckoutStore::open_read_only(root.path())
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn newer_schema_store_reads_as_absent() {
        let (_cache, _guard) = isolated_cache();
        let root = tempfile::TempDir::new().unwrap();
        write_snapshot(root.path(), &sample(root.path()), None, None, None).unwrap();
        {
            let conn = Connection::open(checkout_db_path(root.path())).unwrap();
            conn.pragma_update(None, "user_version", schema::CHECKOUT_SCHEMA_VERSION + 1)
                .unwrap();
        }
        assert!(
            CheckoutStore::open_read_only(root.path())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn distinct_worktree_roots_never_share_a_bucket() {
        let (_cache, _guard) = isolated_cache();
        let a = tempfile::TempDir::new().unwrap();
        let b = tempfile::TempDir::new().unwrap();
        assert_ne!(checkout_dir(a.path()), checkout_dir(b.path()));
        assert!(
            checkout_dir(a.path())
                .components()
                .any(|part| part.as_os_str() == CHECKOUTS_DIR)
        );
    }

    #[test]
    fn large_snapshot_parallel_hydration_is_lossless_across_files_edges_and_sections() {
        let (_cache, _guard) = isolated_cache();
        let root = tempfile::TempDir::new().unwrap();
        let mut snapshot = sample(root.path());
        snapshot.files.clear();
        snapshot.edges.clear();

        // Exceed PARALLEL_HYDRATE_THRESHOLD_BYTES (256 KiB) with realistic file
        // payloads, duplicate multi-root paths, edges, and symbol_graph.
        for idx in 0..450 {
            let mut fa = file(&format!("src/mod_{idx:03}.rs"), &format!("hash_{idx:03}"));
            for u in 0..16 {
                fa.symbol_usages.push(crate::types::SymbolUsage {
                    name: format!("sym_{idx}_{u}"),
                    line: u + 1,
                    context: format!("call sym_{idx}_{u}()"),
                });
            }
            snapshot.files.push(fa);
        }
        // Duplicate path to exercise `overlapping_files` merge under parallel path.
        snapshot.files.push(file("src/mod_000.rs", "hash_dup"));
        for idx in 0..449 {
            snapshot.edges.push(GraphEdge {
                from: format!("src/mod_{idx:03}.rs"),
                to: format!("src/mod_{:03}.rs", idx + 1),
                label: "import".to_string(),
            });
        }
        let mut sg = SymbolGraph::new();
        sg.symbols.push(crate::symbols::SymbolNode {
            id: crate::symbols::SymbolId("sym::0".to_string()),
            language: crate::symbols::LanguageId::Swift,
            kind: crate::symbols::SymbolKind::Func,
            name: "sym_0".to_string(),
            qualified_name: Some("mod_000::sym_0".to_string()),
            module: None,
            usr: None,
            file: Some(PathBuf::from("src/mod_000.rs")),
            range: Some(crate::symbols::TextRange {
                start_byte: 0,
                end_byte: 42,
                start_line: 1,
                start_col: 1,
                end_line: 5,
                end_col: 2,
            }),
            signature: None,
            visibility: Some(crate::symbols::SymbolVisibility::Public),
            provenance: crate::symbols::SymbolProvenance::TreeSitter,
        });
        snapshot.symbol_graph = Some(sg);

        write_snapshot(root.path(), &snapshot, None, None, None).unwrap();
        let store = CheckoutStore::open_read_only(root.path()).unwrap().unwrap();
        let hydrated = store.hydrate().unwrap();
        assert_eq!(hydrated.files.len(), snapshot.files.len());
        assert_eq!(hydrated.edges.len(), snapshot.edges.len());
        assert_eq!(
            serde_json::to_value(&hydrated).unwrap(),
            serde_json::to_value(&snapshot).unwrap(),
            "parallel hydration must match snapshot byte-for-byte"
        );
    }

    #[test]
    #[ignore = "manual benchmark profiling on LOCT_BENCH_DB"]
    fn profile_hydrate_from_env() {
        let db_path =
            std::env::var("LOCT_BENCH_DB").expect("set LOCT_BENCH_DB to a checkout database path");
        let db_path = PathBuf::from(db_path);
        let t_total = std::time::Instant::now();
        let store = CheckoutStore::open_read_only_at(&db_path)
            .unwrap()
            .expect("store exists");
        let t_open = t_total.elapsed();

        let t_hyd = std::time::Instant::now();
        let (snap, generation) = store.hydrate_with_generation().unwrap();
        let hyd_elapsed = t_hyd.elapsed();
        eprintln!(
            "PROFILE {} (gen={generation}, files={}, edges={}): open={:?}, hydrate_total={:?}, total={:?}",
            db_path.display(),
            snap.files.len(),
            snap.edges.len(),
            t_open,
            hyd_elapsed,
            t_total.elapsed()
        );

        // Breakdown of phases:
        let t0 = std::time::Instant::now();
        let tx = store.conn.unchecked_transaction().unwrap();
        let _meta: SnapshotMetadata = section(&tx, schema::SECTION_METADATA).unwrap().unwrap();
        let t_meta = t0.elapsed();

        let t1 = std::time::Instant::now();
        let mut ordered: Vec<(i64, String)> = Vec::new();
        {
            let mut stmt = tx.prepare("SELECT ord, payload_json FROM files").unwrap();
            let rows = stmt
                .query_map([], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                })
                .unwrap();
            for row in rows {
                ordered.push(row.unwrap());
            }
            let mut stmt = tx
                .prepare("SELECT ord, payload_json FROM overlapping_files")
                .unwrap();
            let rows = stmt
                .query_map([], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                })
                .unwrap();
            for row in rows {
                ordered.push(row.unwrap());
            }
        }
        let t_files_sql = t1.elapsed();

        let t2 = std::time::Instant::now();
        ordered.sort_by_key(|(ord, _)| *ord);
        let t_files_sort = t2.elapsed();

        let t3 = std::time::Instant::now();
        let mut files = Vec::with_capacity(ordered.len());
        for (_, payload) in &ordered {
            files.push(decode::<FileAnalysis>(payload).unwrap());
        }
        let t_files_json = t3.elapsed();

        let t4 = std::time::Instant::now();
        let mut edge_jsons = Vec::new();
        {
            let mut stmt = tx
                .prepare("SELECT payload_json FROM edges ORDER BY from_path, to_path, kind, rowid")
                .unwrap();
            let rows = stmt.query_map([], |row| row.get::<_, String>(0)).unwrap();
            for row in rows {
                edge_jsons.push(row.unwrap());
            }
        }
        let t_edges_sql = t4.elapsed();

        let t5 = std::time::Instant::now();
        let mut edges = Vec::with_capacity(edge_jsons.len());
        for raw in &edge_jsons {
            edges.push(decode::<GraphEdge>(raw).unwrap());
        }
        let t_edges_json = t5.elapsed();

        let t6 = std::time::Instant::now();
        let _ei: Option<std::collections::HashMap<String, Vec<String>>> =
            section(&tx, schema::SECTION_EXPORT_INDEX).unwrap();
        let _cb: Option<Vec<crate::snapshot::CommandBridge>> =
            section(&tx, schema::SECTION_COMMAND_BRIDGES).unwrap();
        let _eb: Option<Vec<crate::snapshot::EventBridge>> =
            section(&tx, schema::SECTION_EVENT_BRIDGES).unwrap();
        let _ba: Option<Vec<crate::snapshot::BarrelFile>> =
            section(&tx, schema::SECTION_BARRELS).unwrap();
        let _sf: Option<crate::semantic::SemanticFacts> =
            section(&tx, schema::SECTION_SEMANTIC_FACTS).unwrap();
        let _sg: Option<crate::symbols::SymbolGraph> =
            section(&tx, schema::SECTION_SYMBOL_GRAPH).unwrap();
        let _sd: Option<crate::fs_utils::GatherDiagnostics> =
            section(&tx, schema::SECTION_SCAN_DIAGNOSTICS).unwrap();
        let t_sections = t6.elapsed();

        eprintln!(
            "BREAKDOWN: meta={:?}, files_sql={:?}, files_sort={:?}, files_json={:?}, edges_sql={:?}, edges_json={:?}, sections={:?}",
            t_meta, t_files_sql, t_files_sort, t_files_json, t_edges_sql, t_edges_json, t_sections
        );
    }
}
