//! Per-checkout SQLite WAL snapshot store and point-query reader.
//!
//! Layout under the cache base (`LOCT_CACHE_DIR` or the platform cache):
//!
//! ```text
//! checkouts/<checkout_id>/snapshot-v<number>.db sealed, one writer, WAL readers
//! blobs/<ANALYSIS_GENERATION>/analyses.db shared content-addressed seeds
//! projects/<project_id>/...                  0.15.x JSON layout (read fallback)
//! ```
//!
//! `checkouts/` and `projects/` are disjoint trees, so 0.15.x and 0.16.x
//! builds sharing one cache never collide. Mutable SQLite files (`.db`,
//! `-wal`, `-shm`) are never hard-linked or shared between checkouts; only
//! the append-only seed store is shared, and only by content address.
//!
//! Public API: [`CheckoutStore`],
//! [`StoreStatus`], [`checkout_dir`], [`SNAPSHOT_DB_FILE`].
//!
//! The proc-macro expansion cache
//! (`analyzer/rust/expand.rs`) lives at
//! `checkout_dir(root).join("proc_macro_cache")`, inside the per-checkout
//! bucket next to `snapshot-v<number>.db`. [`checkout_dir`] returns this bucket.

pub mod blobs;
mod checkout;
mod schema;

#[cfg(test)]
pub(crate) use checkout::write_snapshot;
pub use checkout::{CHECKOUTS_DIR, CheckoutStore, SnapshotRevision, StoreStatus, checkout_dir};
pub(crate) use checkout::{
    CheckoutLease, StoreInspection, invalidate, read_blob_refs_readonly_at, rebind_git_context,
    refuse_newer_schema_store, store_present, stored_input_key, try_checkout_retirement,
    write_snapshot_with_revision,
};

const STORE_PREFIX: &str = "snapshot-v";
const GENERATION_PREFIX: &str = "loctree-structural-v";

const fn generation_digits(generation: &str) -> Option<&str> {
    let bytes = generation.as_bytes();
    let prefix = GENERATION_PREFIX.as_bytes();
    if bytes.len() < prefix.len() {
        return None;
    }
    let mut offset = 0;
    while offset < prefix.len() {
        if bytes[offset] != prefix[offset] {
            return None;
        }
        offset += 1;
    }
    let tail = bytes.split_at(offset).1;
    let mut end = 0;
    while end < tail.len() && tail[end].is_ascii_digit() {
        end += 1;
    }
    if end == 0 || (end < tail.len() && tail[end] != b'-') {
        return None;
    }
    match std::str::from_utf8(tail.split_at(end).0) {
        Ok(digits) => Some(digits),
        Err(_) => None,
    }
}

pub(crate) fn analysis_generation_number(generation: &str) -> Option<u64> {
    generation_digits(generation)?.parse().ok()
}

const GENERATION_DIGITS: &str =
    generation_digits(crate::snapshot::ANALYSIS_GENERATION).expect("analysis generation number");
pub(crate) const STORE_GENERATION: u64 = match u64::from_str_radix(GENERATION_DIGITS, 10) {
    Ok(generation) => generation,
    Err(_) => panic!("invalid analysis generation number"),
};

const STORE_STEM: &str = const_format::concatcp!(STORE_PREFIX, GENERATION_DIGITS);
/// Name of the per-checkout store inside [`checkout_dir`].
pub const SNAPSHOT_DB_FILE: &str = const_format::concatcp!(STORE_STEM, ".db");
pub(crate) const SNAPSHOT_DB_WAL: &str = const_format::concatcp!(SNAPSHOT_DB_FILE, "-wal");
pub(crate) const SNAPSHOT_DB_SHM: &str = const_format::concatcp!(SNAPSHOT_DB_FILE, "-shm");
pub(crate) const INVALID_MARKER: &str = const_format::concatcp!(SNAPSHOT_DB_FILE, ".invalid");
pub(crate) const REUSE_FENCE_FILE: &str = const_format::concatcp!(STORE_STEM, ".reuse-fence");

pub(crate) fn is_newer_reuse_fence(name: &str) -> bool {
    name.strip_suffix(".reuse-fence")
        .and_then(store_stem_generation)
        .is_some_and(|generation| generation > STORE_GENERATION)
}

/// Generation encoded in a checkout database filename.
pub fn snapshot_db_generation(name: &str) -> Option<u64> {
    store_stem_generation(name.strip_suffix(".db")?)
}

fn store_stem_generation(stem: &str) -> Option<u64> {
    let digits = stem.strip_prefix(STORE_PREFIX)?;
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}
