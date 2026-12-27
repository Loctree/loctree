//! Per-checkout SQLite WAL snapshot store and point-query reader.
//!
//! Layout under the cache base (`LOCT_CACHE_DIR` or the platform cache):
//!
//! ```text
//! checkouts/<checkout_id>/snapshot-v15.db sealed, one writer, WAL readers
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
//! bucket next to `snapshot-v15.db`. [`checkout_dir`] returns this bucket.

pub mod blobs;
mod checkout;
mod schema;

pub use checkout::{CHECKOUTS_DIR, CheckoutStore, StoreStatus, checkout_dir};
pub(crate) use checkout::{
    StoreInspection, invalidate, read_blob_refs_readonly_at, rebind_git_context,
    refuse_newer_schema_store, store_present, stored_input_key, try_checkout_retirement,
    write_snapshot,
};

/// Private-source-aware stores must not open the unversioned database:
/// older CLI and embedded readers would otherwise overwrite this generation.
/// File name of the per-checkout store inside [`checkout_dir`].
pub const SNAPSHOT_DB_FILE: &str = "snapshot-v15.db";
