//! SQLite schema for the per-checkout snapshot store (`snapshot.db`) and the
//! shared content-addressed analysis seed store (`analyses.db`).
//!
//! The schema version lives in `PRAGMA user_version`. A database written by
//! a newer loctree (higher `user_version`) is never read or rewritten by this
//! build: readers report it as absent (`Ok(None)`), writers refuse with a
//! typed `InvalidData` error so the caller keeps the legacy JSON path.

use rusqlite::Connection;
use std::io;

/// Current `snapshot.db` schema version (`PRAGMA user_version`).
pub(crate) const CHECKOUT_SCHEMA_VERSION: i64 = 1;

/// Current `analyses.db` schema version (`PRAGMA user_version`).
pub(crate) const BLOBS_SCHEMA_VERSION: i64 = 1;

/// Per-checkout tables.
///
/// - `meta`: scalar facts (`generation`, `analysis_generation`, `scan_id`,
///   `git_commit`, `root`, `checkout_id`, `journal_mode`, ...), all TEXT.
/// - `files`: one `FileAnalysis` per row, `ord` preserves `Snapshot::files`
///   order so hydration is byte-for-byte the same vector.
/// - `overlapping_files`: rows whose `rel_path` collides with an earlier row
///   in the same snapshot (multi-root scans where two roots own the same
///   relative path). Point queries serve the first (deterministic) row from
///   `files`; hydration merges both tables by `ord` so no record is lost.
/// - `edges`: `GraphEdge` rows. `(from_path, to_path, kind)` and
///   `(to_path, from_path, kind)` indexes cover the point queries
///   (`dependencies` / `importers`) without touching the table rows.
/// - `sections`: remaining top-level `Snapshot` sections as JSON payloads
///   (`metadata`, `export_index`, `command_bridges`, ...). Optional sections
///   that are `None` have no row.
const CHECKOUT_SCHEMA_V1: &str = "
CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY NOT NULL,
    value TEXT NOT NULL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS files (
    rel_path     TEXT PRIMARY KEY NOT NULL,
    ord          INTEGER NOT NULL,
    content_hash TEXT NOT NULL,
    payload_json TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS files_by_ord ON files(ord);
CREATE TABLE IF NOT EXISTS overlapping_files (
    ord          INTEGER PRIMARY KEY NOT NULL,
    payload_json TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS edges (
    from_path    TEXT NOT NULL,
    to_path      TEXT NOT NULL,
    kind         TEXT NOT NULL,
    payload_json TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS edges_from_to ON edges(from_path, to_path, kind);
CREATE INDEX IF NOT EXISTS edges_to_from ON edges(to_path, from_path, kind);
CREATE TABLE IF NOT EXISTS sections (
    name         TEXT PRIMARY KEY NOT NULL,
    payload_json TEXT NOT NULL
) WITHOUT ROWID;
";

/// Shared, append-only seed store. `seed_key` is the content address
/// (`sha256(ANALYSIS_GENERATION, rel_path, content_hash, resolver_fingerprint)`);
/// `(rel_path, resolver_fingerprint)` lets a seeding checkout skip hashing
/// files that have no candidate at all.
const BLOBS_SCHEMA_V1: &str = "
CREATE TABLE IF NOT EXISTS analyses (
    seed_key             TEXT PRIMARY KEY NOT NULL,
    rel_path             TEXT NOT NULL,
    content_hash         TEXT NOT NULL,
    resolver_fingerprint TEXT NOT NULL,
    payload_json         TEXT NOT NULL
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS analyses_by_path ON analyses(rel_path, resolver_fingerprint);
";

/// Section names persisted in `sections`. `metadata` is mandatory.
pub(crate) const SECTION_METADATA: &str = "metadata";
pub(crate) const SECTION_EXPORT_INDEX: &str = "export_index";
pub(crate) const SECTION_COMMAND_BRIDGES: &str = "command_bridges";
pub(crate) const SECTION_EVENT_BRIDGES: &str = "event_bridges";
pub(crate) const SECTION_BARRELS: &str = "barrels";
pub(crate) const SECTION_SEMANTIC_FACTS: &str = "semantic_facts";
pub(crate) const SECTION_SYMBOL_GRAPH: &str = "symbol_graph";
pub(crate) const SECTION_LINK_INPUTS: &str = "link_inputs";
pub(crate) const SECTION_SCAN_DIAGNOSTICS: &str = "scan_diagnostics";

/// `meta` keys.
pub(crate) const META_GENERATION: &str = "generation";
/// Private handoff identity, bound to the generation in the same transaction.
pub(crate) const META_INDEX_ID: &str = "index_id";
pub(crate) const META_QUERY_SCAN: &str = "query_scan_v1";
pub(crate) const META_SCHEMA_VERSION: &str = "snapshot_schema_version";
pub(crate) const META_ANALYSIS_GENERATION: &str = "analysis_generation";
pub(crate) const META_ROOT: &str = "root";
pub(crate) const META_CHECKOUT_ID: &str = "checkout_id";
pub(crate) const META_SCAN_ID: &str = "scan_id";
pub(crate) const META_GIT_COMMIT: &str = "git_commit";
pub(crate) const META_GENERATED_AT: &str = "generated_at";
pub(crate) const META_WRITTEN_AT_UNIX: &str = "written_at_unix";
pub(crate) const META_WRITER_PID: &str = "writer_pid";
pub(crate) const META_JOURNAL_MODE: &str = "journal_mode";
pub(crate) const META_FILE_COUNT: &str = "file_count";
/// Complete-input key (`snapshot::store::input_key`) captured before the
/// scan read any source. Lets a later commit without content drift rebind
/// HEAD instead of rescanning (DB-first `reuse_input`).
pub(crate) const META_INPUT_KEY: &str = "input_key";
pub(crate) const META_EDGE_COUNT: &str = "edge_count";
/// Binding to the 0.15 JSON publication written in the same save
/// (`<view payload_sha256>:<alias length>:<alias mtime ns>`), empty when no
/// JSON was published. Loads prefer the store only when it provably mirrors
/// the JSON generation it would shadow.
pub(crate) const META_LEGACY_PAYLOAD_SHA256: &str = "legacy_payload_sha256";

pub(crate) fn sql_err(err: rusqlite::Error) -> io::Error {
    let kind = match err.sqlite_error_code() {
        Some(rusqlite::ErrorCode::DatabaseBusy) | Some(rusqlite::ErrorCode::DatabaseLocked) => {
            io::ErrorKind::WouldBlock
        }
        Some(rusqlite::ErrorCode::DiskFull) => io::ErrorKind::StorageFull,
        Some(rusqlite::ErrorCode::ReadOnly) | Some(rusqlite::ErrorCode::PermissionDenied) => {
            io::ErrorKind::PermissionDenied
        }
        Some(rusqlite::ErrorCode::NotADatabase) | Some(rusqlite::ErrorCode::DatabaseCorrupt) => {
            io::ErrorKind::InvalidData
        }
        _ => io::ErrorKind::Other,
    };
    io::Error::new(kind, format!("snapshot store (sqlite): {err}"))
}

pub(crate) fn user_version(conn: &Connection) -> io::Result<i64> {
    conn.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
        .map_err(sql_err)
}

/// Create or validate the checkout schema on a read-write connection.
pub(crate) fn ensure_checkout_schema(conn: &Connection) -> io::Result<()> {
    ensure_schema(
        conn,
        CHECKOUT_SCHEMA_VERSION,
        CHECKOUT_SCHEMA_V1,
        super::SNAPSHOT_DB_FILE,
    )
}

/// Create or validate the blob schema on a read-write connection.
pub(crate) fn ensure_blobs_schema(conn: &Connection) -> io::Result<()> {
    ensure_schema(conn, BLOBS_SCHEMA_VERSION, BLOBS_SCHEMA_V1, "analyses.db")
}

fn ensure_schema(conn: &Connection, current: i64, ddl: &str, label: &str) -> io::Result<()> {
    let found = user_version(conn)?;
    if found > current {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{label} schema version {found} is newer than this loctree build supports ({current}); \
                 upgrade loctree or remove the cache bucket with `loct cache clean`"
            ),
        ));
    }
    // `found <= current`: the DDL is `IF NOT EXISTS`-idempotent, so re-running
    // it on a current-version store also creates tables added within v1
    // during the unreleased 0.16.0 window (`overlapping_files`). v1 is the
    // first version, so any lower value is an empty/uninitialised file.
    // Future migrations chain here.
    conn.execute_batch(ddl).map_err(sql_err)?;
    conn.pragma_update(None, "user_version", current)
        .map_err(sql_err)?;
    Ok(())
}

/// Prefer WAL; fall back to `TRUNCATE` on filesystems that cannot host the
/// WAL shared-memory index (network mounts, some containers). Returns the
/// journal mode SQLite actually reports, lower-cased.
pub(crate) fn enable_wal_or_truncate(conn: &Connection) -> io::Result<String> {
    let mode = query_journal_mode(conn, "PRAGMA journal_mode=WAL")?;
    if mode == "wal" {
        return Ok(mode);
    }
    query_journal_mode(conn, "PRAGMA journal_mode=TRUNCATE")
}

fn query_journal_mode(conn: &Connection, sql: &str) -> io::Result<String> {
    conn.query_row(sql, [], |row| row.get::<_, String>(0))
        .map(|mode| mode.to_ascii_lowercase())
        .map_err(sql_err)
}

/// Open an existing SQLite database strictly read-only without creating `.lease`,
/// `-wal`, or `-shm` sidecar files. Used by cache inventory and pruning, where
/// a sidecar left or held by the inspection would count toward the measured size.
pub(crate) fn open_readonly_for_inspection(
    db_path: &std::path::Path,
) -> io::Result<Option<Connection>> {
    use rusqlite::OpenFlags;
    use std::fs;

    match fs::symlink_metadata(db_path) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => {
            return Err(io::Error::other(format!(
                "SQLite store is not a regular file: {}",
                db_path.display()
            )));
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    }

    // SQLite can create sidecars even on a read-only connection. An
    // immutable connection avoids that, but ignores committed WAL frames.
    // Never use that fallback to decide which live seeds can be removed.
    let mut wal = db_path.as_os_str().to_owned();
    wal.push("-wal");
    if std::path::Path::new(&wal).try_exists()? {
        let mut shm = db_path.as_os_str().to_owned();
        shm.push("-shm");
        if !fs::symlink_metadata(wal)?.is_file() || !fs::symlink_metadata(shm)?.is_file() {
            return Err(io::Error::other("cannot verify SQLite WAL"));
        }
        let conn = Connection::open_with_flags(
            db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(sql_err)?;
        user_version(&conn)?;
        return Ok(Some(conn));
    }
    open_immutable(db_path).map(Some)
}

/// Queries may skip WAL and file locking only on a non-writable cache with
/// no WAL file, even if the WAL would be empty.
pub(crate) fn open_immutable_if_readonly(
    db_path: &std::path::Path,
) -> io::Result<Option<Connection>> {
    let dir = db_path
        .parent()
        .ok_or_else(|| io::Error::other("missing SQLite store directory"))?;
    if !write_access_denied(dir) || !write_access_denied(db_path) {
        return Ok(None);
    }
    let mut wal = db_path.as_os_str().to_owned();
    wal.push("-wal");
    match std::fs::symlink_metadata(wal) {
        Ok(_) => return Ok(None),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    open_immutable(db_path).map(Some)
}

fn open_immutable(db_path: &std::path::Path) -> io::Result<Connection> {
    use rusqlite::OpenFlags;

    let abs = if db_path.is_absolute() {
        db_path.to_path_buf()
    } else {
        std::env::current_dir()?.join(db_path)
    };
    let conn = Connection::open_with_flags(
        sqlite_immutable_ro_uri(&abs),
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(sql_err)?;
    Ok(conn)
}

fn write_access_denied(path: &std::path::Path) -> bool {
    check_write_access(path).is_err_and(|error| {
        matches!(
            error.kind(),
            io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem
        )
    })
}

#[cfg(unix)]
fn check_write_access(path: &std::path::Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let path = CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: path is a NUL-terminated string valid for this access check.
    let result =
        unsafe { libc::faccessat(libc::AT_FDCWD, path.as_ptr(), libc::W_OK, libc::AT_EACCESS) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(windows)]
fn check_write_access(path: &std::path::Path) -> io::Result<()> {
    use std::os::windows::fs::OpenOptionsExt;

    // This access bit is FILE_ADD_FILE for a directory and FILE_WRITE_DATA
    // for a file. Opening an existing handle makes no changes.
    const FILE_WRITE_DATA: u32 = 0x0002;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const ERROR_WRITE_PROTECT: i32 = 19;
    std::fs::OpenOptions::new()
        .access_mode(FILE_WRITE_DATA)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .map(drop)
        .map_err(|error| {
            if error.raw_os_error() == Some(ERROR_WRITE_PROTECT) {
                io::Error::from(io::ErrorKind::ReadOnlyFilesystem)
            } else {
                error
            }
        })
}

#[cfg(not(any(unix, windows)))]
fn check_write_access(_path: &std::path::Path) -> io::Result<()> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

fn sqlite_immutable_ro_uri(path: &std::path::Path) -> String {
    #[cfg(windows)]
    let windows_path = path.to_string_lossy().replace('\\', "/");
    #[cfg(windows)]
    let raw = windows_path.as_bytes();
    #[cfg(not(windows))]
    let raw = path.as_os_str().as_encoded_bytes();

    const HEX: &[u8] = b"0123456789ABCDEF";
    let mut encoded = String::with_capacity(raw.len() + 32);
    encoded.push_str("file:");
    if !raw.starts_with(b"/") {
        encoded.push('/');
    }
    for &byte in raw {
        if byte.is_ascii_alphanumeric() || b"/:._-~".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            encoded.push('%');
            encoded.push(char::from(HEX[usize::from(byte >> 4)]));
            encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
    encoded.push_str("?mode=ro&immutable=1");
    encoded
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkout_schema_is_created_once_and_versioned() {
        let conn = Connection::open_in_memory().expect("memory db");
        assert_eq!(user_version(&conn).unwrap(), 0);
        ensure_checkout_schema(&conn).unwrap();
        assert_eq!(user_version(&conn).unwrap(), CHECKOUT_SCHEMA_VERSION);
        // Idempotent.
        ensure_checkout_schema(&conn).unwrap();
        let tables: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN ('meta','files','edges','sections')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(tables, 4);
    }

    #[test]
    fn newer_schema_version_is_refused_for_writes() {
        let conn = Connection::open_in_memory().expect("memory db");
        conn.pragma_update(None, "user_version", CHECKOUT_SCHEMA_VERSION + 1)
            .unwrap();
        let err = ensure_checkout_schema(&conn).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("newer"));
    }

    #[test]
    fn blobs_schema_is_created() {
        let conn = Connection::open_in_memory().expect("memory db");
        ensure_blobs_schema(&conn).unwrap();
        assert_eq!(user_version(&conn).unwrap(), BLOBS_SCHEMA_VERSION);
    }
}
