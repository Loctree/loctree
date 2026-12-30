//! Handler for `loct cache` commands (list, stats, clean, prune).

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use std::{fs, io};

use crate::cli::command::{CacheAction, CacheOptions};
use crate::snapshot::{
    Snapshot, SnapshotCacheLock, SnapshotMetadata, cache_base_dir, project_cache_dir,
    reclaim_dead_lock_metadata, try_clean_lock, validate_cache_base_for_root,
    validate_cache_override,
};
use crate::snapshot_db::blobs::{
    ANALYSES_DB_FILE, BLOBS_DIR, BlobEntriesIndex, gc_orphan_rows, generation_segment,
    load_blob_entries_readonly,
};
use crate::snapshot_db::{
    CHECKOUTS_DIR, CheckoutLease, CheckoutStore, SNAPSHOT_DB_FILE, STORE_GENERATION,
    StoreInspection, analysis_generation_number, checkout_dir, is_newer_reuse_fence,
    read_blob_refs_readonly_at, snapshot_db_generation,
};
use time::{OffsetDateTime, format_description::well_known::Iso8601};

use super::super::DispatchResult;
use super::context::atlas::{
    CONTEXT_ATLAS_DIR, CONTEXT_ATLAS_RUNS_DIR, TASK_ATLAS_KEEP_LAST, atlas_dir_for_project,
    checked_task_atlas_runs, prune_incompatible_atlases, prune_project_task_atlases,
};
use super::resource_limits::{
    CACHE_ENUM_TIME_CEILING, DirSizeSample, EnumerationBudget, MAX_LIST_ROWS,
    MAX_SNAPSHOT_METADATA_PARSE_BYTES, MAX_WALK_ENTRIES_PER_BUCKET, SnapshotMetadataRead,
    read_snapshot_metadata_bounded,
};

pub fn handle_cache_command(opts: &CacheOptions) -> DispatchResult {
    let validation = validate_cache_override().and_then(|()| {
        let project = match &opts.action {
            CacheAction::List {
                all: false,
                project,
            } => resolve_list_project_root(project.as_deref()),
            CacheAction::Clean { project, .. } => project.clone(),
            CacheAction::List { all: true, .. } => None,
        };
        project
            .as_deref()
            .map_or(Ok(()), validate_cache_base_for_root)
    });
    if let Err(err) = validation {
        eprintln!("[loct][cache] {err}");
        return DispatchResult::Exit(2);
    }
    match &opts.action {
        CacheAction::List { all, project } => handle_list(*all, project.as_deref()),
        CacheAction::Clean {
            all,
            project,
            older_than,
            max_size,
            force,
        } => handle_clean(
            *all,
            project.as_deref(),
            older_than.as_deref(),
            max_size.as_deref(),
            *force,
        ),
    }
}

/// `loct cache list` is project-local by default:
/// the global inventory walks every bucket and reads every snapshot's
/// metadata, which is exactly the enumeration that blew past resource
/// ceilings. The global walk stays available behind explicit `--all`.
fn handle_list(all: bool, project: Option<&Path>) -> DispatchResult {
    let base = cache_base_dir();
    let projects_dir = base.join("projects");
    let checkouts_dir = base.join(CHECKOUTS_DIR);
    let blobs_dir = base.join(BLOBS_DIR);

    if !projects_dir.exists() && !checkouts_dir.exists() && !blobs_dir.exists() {
        println!("No cached projects found.");
        println!("Cache dir: {}", base.display());
        return DispatchResult::Exit(0);
    }

    if all {
        return handle_list_global(&base);
    }

    let Some(project_root) = resolve_list_project_root(project) else {
        let global_bucket_count = count_global_buckets(&projects_dir, &checkouts_dir);
        let blob_store_count = count_cache_buckets(&blobs_dir);
        println!(
            "Not inside a scanned project. `loct cache list` is project-local by default;\n\
             pass --project <DIR> or opt in to the global inventory with `loct cache list --all`."
        );
        println!(
            "Global cache holds {}{} bucket(s) and {}{} blob store(s) at {}.",
            if global_bucket_count.incomplete {
                "≥"
            } else {
                ""
            },
            global_bucket_count.count,
            if blob_store_count.incomplete {
                "≥"
            } else {
                ""
            },
            blob_store_count.count,
            base.display()
        );
        return DispatchResult::Exit(0);
    };

    let bucket_dir = project_cache_dir(&project_root);
    let checkout_bucket = checkout_dir(&project_root);
    let bucket_id = bucket_dir
        .file_name()
        .or_else(|| checkout_bucket.file_name())
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_default();
    let global_bucket_count = count_global_buckets(&projects_dir, &checkouts_dir);
    let other_buckets = global_bucket_count.count.saturating_sub(1);

    println!("Cache scope: project-local ({})", project_root.display());

    let has_project = bucket_dir.is_dir();
    let has_checkout = checkout_bucket.is_dir();
    if !has_project && !has_checkout {
        println!(
            "No cache found for project {} (bucket {}).",
            project_root.display(),
            bucket_id
        );
        println!(
            "Global cache holds {}{} bucket(s) — use `loct cache list --all` for the full inventory.",
            if global_bucket_count.incomplete {
                "≥"
            } else {
                ""
            },
            global_bucket_count.count
        );
        return DispatchResult::Exit(0);
    }

    let budget = EnumerationBudget::start(CACHE_ENUM_TIME_CEILING);
    let row = collect_combined_bucket_row(
        &bucket_id,
        has_project.then_some(bucket_dir.as_path()),
        has_checkout.then_some(checkout_bucket.as_path()),
        Some(&budget),
        &mut HashSet::new(),
    );

    println!("Cache: {}", base.display());
    println!();
    println!("Org/Repo | Path | Cache size MB | Meta");
    println!("--- | --- | --- | ---");
    print_bucket_row(&row.row);
    print_store_inventory(&base, Some(&bucket_id));
    println!();
    println!(
        "{}{} other bucket(s) in the global cache — use `loct cache list --all` for the full inventory.",
        if global_bucket_count.incomplete {
            "≥"
        } else {
            ""
        },
        other_buckets
    );

    DispatchResult::Exit(0)
}

/// Bounded global inventory (explicit `--all` opt-in): per-bucket walks are
/// entry-capped, snapshot metadata is stream-parsed behind a size ceiling,
/// the whole pass carries a wall-clock budget, and output is row-capped.
/// Accounts truthfully for `projects/`, `checkouts/`, `blobs/`, and `objects/`.
fn handle_list_global(base: &Path) -> DispatchResult {
    let budget = EnumerationBudget::start(CACHE_ENUM_TIME_CEILING);
    let projects_dir = base.join("projects");
    let checkouts_dir = base.join(CHECKOUTS_DIR);
    let blobs_dir = base.join(BLOBS_DIR);
    let objects_dir = base.join("objects");

    let mut bucket_dirs: BTreeMap<String, (Option<PathBuf>, Option<PathBuf>)> = BTreeMap::new();
    let mut top_errors: usize = 0;
    let mut time_ceiling_hit = false;

    if projects_dir.exists() {
        match crate::fs_utils::read_dir_within(base, &projects_dir) {
            Ok(entries) => {
                let summary = visit_cache_bucket_entries(entries, Some(&budget), |entry| {
                    let bucket_id = entry.file_name().to_string_lossy().to_string();
                    bucket_dirs.entry(bucket_id).or_default().0 = Some(entry.path());
                });
                top_errors += summary.errors;
                time_ceiling_hit |= summary.time_ceiling_hit;
            }
            Err(err) => {
                eprintln!("Failed to read cache projects directory: {}", err);
                return DispatchResult::Exit(1);
            }
        }
    }

    if checkouts_dir.exists() {
        match crate::fs_utils::read_dir_within(base, &checkouts_dir) {
            Ok(entries) => {
                let summary = visit_cache_bucket_entries(entries, Some(&budget), |entry| {
                    let bucket_id = entry.file_name().to_string_lossy().to_string();
                    bucket_dirs.entry(bucket_id).or_default().1 = Some(entry.path());
                });
                top_errors += summary.errors;
                time_ceiling_hit |= summary.time_ceiling_hit;
            }
            Err(err) => {
                eprintln!("Failed to read cache checkouts directory: {}", err);
                return DispatchResult::Exit(1);
            }
        }
    }

    let mut total_projects_bytes: u64 = 0;
    let mut total_checkouts_bytes: u64 = 0;
    let mut measured_bucket_count: usize = 0;
    let mut any_size_lower_bound = false;
    let mut rows: Vec<CacheBucketRow> = Vec::with_capacity(MAX_LIST_ROWS);
    let mut seen_files = HashSet::new();

    for (bucket_id, (proj_dir, co_dir)) in &bucket_dirs {
        if budget.exceeded() {
            time_ceiling_hit = true;
            break;
        }
        let combined = collect_combined_bucket_row(
            bucket_id,
            proj_dir.as_deref(),
            co_dir.as_deref(),
            Some(&budget),
            &mut seen_files,
        );
        measured_bucket_count = measured_bucket_count.saturating_add(1);
        total_projects_bytes = total_projects_bytes.saturating_add(combined.projects_bytes);
        total_checkouts_bytes = total_checkouts_bytes.saturating_add(combined.checkouts_bytes);
        any_size_lower_bound |= combined.row.truncated;
        retain_cache_bucket_row(&mut rows, combined.row, MAX_LIST_ROWS);
    }

    let mut total_blobs_bytes: u64 = 0;
    let mut blob_store_count: usize = 0;
    if blobs_dir.exists()
        && let Ok(entries) = crate::fs_utils::read_dir_within(base, &blobs_dir)
    {
        let summary = visit_cache_bucket_entries(entries, Some(&budget), |entry| {
            let sample = dir_size_shared(&entry.path(), &mut seen_files);
            total_blobs_bytes = total_blobs_bytes.saturating_add(sample.bytes);
            any_size_lower_bound |= sample.truncated;
            blob_store_count = blob_store_count.saturating_add(1);
        });
        top_errors += summary.errors;
        time_ceiling_hit |= summary.time_ceiling_hit;
    }

    let mut objects_extra_bytes: u64 = 0;
    if objects_dir.exists() && !budget.exceeded() {
        let sample = dir_size_shared(&objects_dir, &mut seen_files);
        objects_extra_bytes = sample.bytes;
        any_size_lower_bound |= sample.truncated;
    }

    rows.sort_by(cache_bucket_row_order);

    if measured_bucket_count == 0 && blob_store_count == 0 && !time_ceiling_hit && top_errors == 0 {
        println!("No cached projects found.");
        println!("Cache dir: {}", base.display());
        return DispatchResult::Exit(0);
    }

    println!("Cache: {}", base.display());
    if !rows.is_empty() {
        println!();
        println!("Org/Repo | Path | Cache size MB | Meta");
        println!("--- | --- | --- | ---");

        for row in &rows {
            print_bucket_row(row);
        }
    }

    let omitted_rows = measured_bucket_count.saturating_sub(rows.len());
    let grand_total_bytes = total_projects_bytes
        .saturating_add(total_checkouts_bytes)
        .saturating_add(total_blobs_bytes)
        .saturating_add(objects_extra_bytes);

    println!();
    let bucket_count_is_lower_bound = top_errors > 0 || time_ceiling_hit;
    let total_size_is_lower_bound = bucket_count_is_lower_bound || any_size_lower_bound;
    let mut store_parts = vec![
        format!("{} projects", format_size(total_projects_bytes)),
        format!("{} checkouts", format_size(total_checkouts_bytes)),
        format!("{} blobs", format_size(total_blobs_bytes)),
    ];
    if objects_extra_bytes > 0 {
        store_parts.push(format!("{} objects", format_size(objects_extra_bytes)));
    }
    println!(
        "{}{} cache bucket(s), {}{:.2} MB total ({}: {})",
        if bucket_count_is_lower_bound {
            "≥"
        } else {
            ""
        },
        measured_bucket_count,
        if total_size_is_lower_bound { "≥" } else { "" },
        size_in_mb(grand_total_bytes),
        format_size(grand_total_bytes),
        store_parts.join(", "),
    );
    println!("Shared hardlinked payloads are counted once across the inventory.");
    if omitted_rows > 0 {
        println!(
            "note: output truncated to {} rows ({} measured row(s) omitted) — narrow with --project <DIR>.",
            MAX_LIST_ROWS, omitted_rows
        );
    }
    if time_ceiling_hit {
        println!(
            "note: enumeration stopped at the {}s time ceiling; remaining cache entries were not inspected — narrow with --project <DIR>.",
            budget.ceiling_secs()
        );
    }
    if top_errors > 0 {
        println!(
            "note: cache bucket enumeration encountered {} filesystem/metadata error(s); bucket count and total size are lower bounds.",
            top_errors
        );
    }
    print_store_inventory(base, None);

    DispatchResult::Exit(0)
}

fn cache_bucket_row_order(a: &CacheBucketRow, b: &CacheBucketRow) -> Ordering {
    b.size_bytes
        .cmp(&a.size_bytes)
        .then_with(|| a.org_repo.cmp(&b.org_repo))
        .then_with(|| a.project_path.cmp(&b.project_path))
}

fn retain_cache_bucket_row(rows: &mut Vec<CacheBucketRow>, row: CacheBucketRow, limit: usize) {
    if limit == 0 {
        return;
    }
    if rows.len() < limit {
        rows.push(row);
        return;
    }

    let worst_index = rows
        .iter()
        .enumerate()
        .max_by(|(_, a), (_, b)| cache_bucket_row_order(a, b))
        .map(|(index, _)| index)
        .expect("a full bounded row set is non-empty");
    if cache_bucket_row_order(&row, &rows[worst_index]).is_lt() {
        rows[worst_index] = row;
    }
}

fn print_bucket_row(row: &CacheBucketRow) {
    println!(
        "{} | {} | {}{:.2} | {}",
        row.org_repo,
        row.project_path,
        if row.truncated { "≥" } else { "" },
        size_in_mb(row.size_bytes),
        row.meta,
    );
}

/// Resolve the project root a project-local `cache list` should target:
/// the explicit `--project` argument (walked up to its loctree root when one
/// exists) or the loctree root above the current working directory.
fn resolve_list_project_root(project: Option<&Path>) -> Option<std::path::PathBuf> {
    match project {
        Some(path) => {
            let absolute = if path.is_relative() {
                std::env::current_dir().unwrap_or_default().join(path)
            } else {
                path.to_path_buf()
            };
            Some(Snapshot::find_loctree_root(&absolute).unwrap_or(absolute))
        }
        None => {
            let cwd = std::env::current_dir().ok()?;
            Snapshot::find_loctree_root(&cwd)
        }
    }
}

/// Cheap bucket count: one `read_dir`, no per-bucket walks.
#[derive(Debug, Default, Clone, Copy)]
struct CacheBucketVisitSummary {
    errors: usize,
    time_ceiling_hit: bool,
}

fn visit_cache_bucket_entries(
    entries: impl IntoIterator<Item = std::io::Result<std::fs::DirEntry>>,
    budget: Option<&EnumerationBudget>,
    mut visit: impl FnMut(std::fs::DirEntry),
) -> CacheBucketVisitSummary {
    let mut summary = CacheBucketVisitSummary::default();

    for entry in entries {
        if budget.is_some_and(EnumerationBudget::exceeded) {
            summary.time_ceiling_hit = true;
            break;
        }

        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => {
                summary.errors += 1;
                continue;
            }
        };
        let metadata = match fs::metadata(entry.path()) {
            Ok(metadata) => metadata,
            Err(_) => {
                summary.errors += 1;
                continue;
            }
        };
        if !metadata.is_dir() {
            continue;
        }
        if budget.is_some_and(EnumerationBudget::exceeded) {
            summary.time_ceiling_hit = true;
            break;
        }

        visit(entry);
    }

    summary
}

#[derive(Debug)]
struct CacheBucketEnumeration {
    entries: Vec<std::fs::DirEntry>,
    errors: usize,
}

impl CacheBucketEnumeration {
    fn into_complete(self) -> Result<Vec<std::fs::DirEntry>, usize> {
        if self.errors == 0 {
            Ok(self.entries)
        } else {
            Err(self.errors)
        }
    }
}

fn collect_cache_bucket_entries(
    entries: impl IntoIterator<Item = std::io::Result<std::fs::DirEntry>>,
) -> CacheBucketEnumeration {
    let mut buckets = Vec::new();
    let summary = visit_cache_bucket_entries(entries, None, |entry| buckets.push(entry));

    CacheBucketEnumeration {
        entries: buckets,
        errors: summary.errors,
    }
}

#[derive(Debug, Clone, Copy)]
struct CacheBucketCount {
    count: usize,
    incomplete: bool,
}

fn count_cache_buckets(dir: &Path) -> CacheBucketCount {
    if !dir.exists() {
        return CacheBucketCount {
            count: 0,
            incomplete: false,
        };
    }
    let budget = EnumerationBudget::start(CACHE_ENUM_TIME_CEILING);
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => {
            return CacheBucketCount {
                count: 0,
                incomplete: true,
            };
        }
    };
    let mut count: usize = 0;
    let summary =
        visit_cache_bucket_entries(entries, Some(&budget), |_| count = count.saturating_add(1));

    CacheBucketCount {
        count,
        incomplete: summary.errors > 0 || summary.time_ceiling_hit,
    }
}

fn count_global_buckets(projects_dir: &Path, checkouts_dir: &Path) -> CacheBucketCount {
    let budget = EnumerationBudget::start(CACHE_ENUM_TIME_CEILING);
    let mut ids = BTreeSet::new();
    let mut incomplete = false;

    for dir in [projects_dir, checkouts_dir] {
        if !dir.exists() {
            continue;
        }
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(_) => {
                incomplete = true;
                continue;
            }
        };
        let summary = visit_cache_bucket_entries(entries, Some(&budget), |entry| {
            ids.insert(entry.file_name().to_string_lossy().into_owned());
        });
        incomplete |= summary.errors > 0 || summary.time_ceiling_hit;
    }

    CacheBucketCount {
        count: ids.len(),
        incomplete,
    }
}

fn handle_clean(
    all: bool,
    project: Option<&std::path::Path>,
    older_than: Option<&str>,
    max_size: Option<&str>,
    force: bool,
) -> DispatchResult {
    let max_age_secs = match older_than {
        Some(raw) => match parse_duration_days(raw) {
            Some(seconds) => Some(seconds),
            None => {
                eprintln!(
                    "Failed to parse --older-than '{}': expected a whole number of days, e.g. 7d or 30d.",
                    raw
                );
                return DispatchResult::Exit(2);
            }
        },
        None => None,
    };

    let size_budget = match max_size {
        Some(raw) => match parse_size_budget(raw) {
            Some(bytes) => Some(bytes),
            None => {
                eprintln!(
                    "Failed to parse --max-size '{}': expected e.g. 1GB, 500MB, 250M, or plain bytes.",
                    raw
                );
                return DispatchResult::Exit(2);
            }
        },
        None => None,
    };

    let base = cache_base_dir();
    let projects_dir = base.join("projects");

    // `--project` is an address. Resolve it before the empty-cache shortcut so
    // an unknown/empty selector cannot report "Nothing to clean" (exit 0) or
    // fall through to cwd.
    if let Some(proj) = project {
        // `--project` is one checkout. Do not scan other `.loctree` trees.
        return handle_clean_project(proj, &projects_dir, all, force);
    }

    // Without filters the parser requires --all.
    handle_prune_filtered(&base, max_age_secs, size_budget, force)
}

fn enumerate_store_sub_entries(
    base: &Path,
    sub: &str,
) -> Result<Vec<std::fs::DirEntry>, (String, usize)> {
    let dir = base.join(sub);
    if dir.is_symlink() {
        eprintln!(
            "Cannot safely enumerate cache buckets through {}.",
            dir.display()
        );
        return Err((sub.to_string(), 1));
    }
    if matches!(dir.try_exists(), Ok(false)) {
        return Ok(Vec::new());
    }
    let enumeration = match crate::fs_utils::read_dir_within(base, &dir) {
        Ok(entries) => collect_cache_bucket_entries(entries),
        Err(err) => {
            eprintln!(
                "Cannot safely enumerate cache buckets in {}: {}.",
                dir.display(),
                err
            );
            return Err((sub.to_string(), 1));
        }
    };
    enumeration.into_complete().and_then(|entries| {
        if entries.iter().any(|e| e.path().is_symlink() || e.file_name().to_str().is_none()) {Err(1)} else {Ok(entries)}
    }).map_err(|errors| {
        eprintln!(
            "Cannot safely enumerate cache buckets: encountered {} filesystem/metadata error(s).",
            errors
        );
        (sub.to_string(), errors)
    })
}

fn owns_lock(path: &Path) -> bool {
    path.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
        n.ends_with(".v15.lock") || n == format!("blobs-{}.lock", generation_segment())
    })
}

// A writer can update an existing view without changing directory mtime.
fn project_revision(dir: &Path) -> io::Result<SystemTime> {
    let mut latest = dir.symlink_metadata()?.modified()?;
    let mut incomplete = false;
    let mut newer = false;
    let truncated = walk_bucket_files(dir, |path, m| {
        newer |= path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(is_newer_reuse_fence);
        match m.modified() {
            Ok(time) => latest = latest.max(time),
            Err(_) => incomplete = true,
        }
    });
    if newer {
        return Err(io::Error::other(
            "project cache contains a newer version's reuse fence",
        ));
    }
    if truncated || incomplete {
        return Err(io::Error::other("incomplete project inventory"));
    }
    Ok(latest)
}

fn entry_effective_mtime(dir: &Path, inner_file: Option<&str>) -> std::io::Result<SystemTime> {
    if let Some(file_name) = inner_file {
        let file_path = dir.join(file_name);
        if let Ok(file_mtime) = file_path.metadata().and_then(|m| m.modified()) {
            return Ok(file_mtime);
        }
    }
    dir.metadata().and_then(|m| m.modified())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PruneBucketKind {
    Project,
    Checkout,
}

struct MeasuredBucketEntry {
    kind: PruneBucketKind,
    files: StoreFiles,

    id: String,
    path: PathBuf,
    mtime: SystemTime,
    reclaimable_bytes: u64,
    project_links: HashMap<FileIdentity, u64>,
}

// A payload is charged to whichever project still retains a link to it.
fn retained_project_size(
    items: &[MeasuredBucketEntry],
    removed: &HashSet<usize>,
) -> (u64, HashSet<FileIdentity>) {
    let mut bytes = 0u64;
    let mut links = HashSet::new();
    for (index, item) in items.iter().enumerate() {
        if item.kind != PruneBucketKind::Project || removed.contains(&index) {
            continue;
        }
        bytes = bytes.saturating_add(item.reclaimable_bytes);
        for (identity, size) in &item.project_links {
            if links.insert(identity.to_owned()) {
                bytes = bytes.saturating_add(*size);
            }
        }
    }
    (bytes, links)
}

struct MeasuredBlobStore {
    gen_id: String,
    path: PathBuf,
    files: StoreFiles,
    total_bytes: u64,
    index: BlobEntriesIndex,
    // Current GC state:
    remove_whole_dir: bool,
    orphan_rows: usize,
    reclaimable_bytes: u64,
}

type BlobKeySet = HashSet<(String, String)>;
// Current and retired databases in one bucket can pin different rows.
type StoreRefs = io::Result<(String, BlobKeySet)>;
type CheckoutRefsMap = HashMap<(usize, &'static str), StoreRefs>;
type LiveRefsByGen = HashMap<String, BlobKeySet>;

impl MeasuredBlobStore {
    fn recompute_for_refs(&mut self, live_refs_by_gen: &LiveRefsByGen) {
        let empty = HashSet::new();
        let refs = live_refs_by_gen.get(&self.gen_id).unwrap_or(&empty);
        let (live, orphaned, bytes) = self.index.estimate_gc(refs, self.total_bytes);
        self.remove_whole_dir = live == 0;
        self.orphan_rows = if live == 0 {
            self.index.total_rows()
        } else {
            orphaned
        };
        self.reclaimable_bytes = if live == 0 {
            self.total_bytes
        } else {
            bytes.min(self.total_bytes)
        };
    }
}

fn store_refs(path: &Path) -> StoreRefs {
    read_blob_refs_readonly_at(path)
        .and_then(|refs| refs.ok_or_else(|| io::Error::other("unreadable store")))
        .and_then(|refs| {
            let generation = match refs.analysis_generation {
                Some(generation) => generation,
                None if path
                    .file_name()
                    .is_some_and(|name| name == SNAPSHOT_DB_FILE) =>
                {
                    generation_segment()
                }
                None => return Err(io::Error::other("retired index has no analysis generation")),
            };
            Ok((generation, refs.files))
        })
        .map_err(|err| {
            io::Error::other(format!(
                "cannot verify references of {}: {err}",
                path.display()
            ))
        })
}

// Only current stores participate in the eviction prefix. Any retired store
// still here survived the first pass, so its references stay live throughout.
fn collect_live_refs_by_gen<'a>(
    checkout_refs: &'a CheckoutRefsMap,
    removed: &HashSet<usize>,
) -> Result<LiveRefsByGen, Vec<&'a io::Error>> {
    let mut errors = Vec::new();
    let mut by_gen = LiveRefsByGen::new();
    for (&(index, db), result) in checkout_refs {
        if db == SNAPSHOT_DB_FILE && removed.contains(&index) {
            continue;
        }
        let (generation, refs) = match result {
            Ok(pair) => pair,
            Err(err) => {
                errors.push(err);
                continue;
            }
        };
        by_gen
            .entry(generation.clone())
            .or_default()
            .extend(refs.iter().cloned());
    }
    if errors.is_empty() {
        Ok(by_gen)
    } else {
        Err(errors)
    }
}

struct PruneInventory {
    bucket_items: Vec<MeasuredBucketEntry>,
    blob_stores: Vec<MeasuredBlobStore>,
    projects_total_before: u64,
    grand_total_before: u64,
    newer_generation_bytes: u64,
    size_incomplete: bool,
    failed: usize,
}

// Finish all filesystem walks and SQLite estimates before taking any bucket lock.
fn measure_prune(base: &Path) -> Result<PruneInventory, DispatchResult> {
    let Ok(project_entries) = enumerate_store_sub_entries(base, "projects") else {
        return Err(DispatchResult::Exit(2));
    };
    let Ok(checkout_entries) = enumerate_store_sub_entries(base, CHECKOUTS_DIR) else {
        return Err(DispatchResult::Exit(2));
    };
    let Ok(blob_entries) = enumerate_store_sub_entries(base, BLOBS_DIR) else {
        return Err(DispatchResult::Exit(2));
    };

    let mut failed = 0usize;
    let mut size_incomplete = false;
    let mut seen_files = HashSet::new();
    let mut bucket_items = Vec::with_capacity(project_entries.len() + checkout_entries.len());
    let mut projects_total_before = 0u64;
    let mut project_link_slots = MAX_WALK_ENTRIES_PER_BUCKET;

    for entry in project_entries {
        let path = entry.path();
        let Ok(mtime) = project_revision(&path) else {
            eprintln!(
                "Cannot safely apply --max-size: bucket measurement was incomplete for {}.",
                path.display()
            );
            failed += 1;
            size_incomplete = true;
            continue;
        };
        let id = entry.file_name().to_string_lossy().into_owned();
        let mut reclaimable_bytes = 0u64;
        let mut project_links = HashMap::new();
        let mut link_ceiling = false;
        let sample = measure_directory(&path, &mut seen_files, |identity, size, links| {
            if links > 1 {
                if project_links.len() as u64 >= project_link_slots
                    && !project_links.contains_key(identity)
                {
                    link_ceiling = true;
                    return;
                }
                project_links.insert(identity.to_owned(), size);
            } else {
                reclaimable_bytes = reclaimable_bytes.saturating_add(size);
            }
        });
        if sample.truncated || link_ceiling {
            eprintln!(
                "Cannot safely apply --max-size: bucket measurement was incomplete for {} \
                 (entry/time ceiling or filesystem/traversal/metadata error). Narrow the \
                 cleanup with --project or --older-than.",
                path.display()
            );
            failed += 1;
            size_incomplete = true;
            continue;
        }
        project_link_slots -= project_links.len() as u64;
        projects_total_before = projects_total_before.saturating_add(sample.bytes);
        bucket_items.push(MeasuredBucketEntry {
            kind: PruneBucketKind::Project,
            files: StoreFiles::default(),
            id,
            path,
            mtime,
            reclaimable_bytes,
            project_links,
        });
    }

    let objects_dir = base.join("objects");
    if objects_dir.is_symlink() {
        eprintln!("Refusing linked objects directory.");
        return Err(DispatchResult::Exit(2));
    }
    let objects_extra_before = if objects_dir.exists() {
        let s = dir_size_shared(&objects_dir, &mut seen_files);
        if s.truncated {
            eprintln!(
                "Cannot safely apply --max-size: bucket measurement was incomplete for {}.",
                objects_dir.display()
            );
            return Err(DispatchResult::Exit(2));
        }
        s.bytes
    } else {
        0
    };

    let mut checkouts_total_before: u64 = 0;
    let mut incomplete_checkout = false;
    let mut newer_generation_bytes = 0;

    for entry in &checkout_entries {
        let path = entry.path();
        let id = entry.file_name().to_string_lossy().into_owned();
        let sample = dir_size_shared(&path, &mut seen_files);
        size_incomplete |= sample.truncated;
        checkouts_total_before += sample.bytes;
        let files = match StoreFiles::checkout(&path) {
            Ok(files) if !sample.truncated => files,
            _ => {
                eprintln!(
                    "Skipped {id}: incomplete checkout measurement. Keeping shared blob rows."
                );
                incomplete_checkout = true;
                failed += 1;
                continue;
            }
        };
        // Future stores are included in the physical total, but their
        // footprint cannot evict this build's indexes.
        newer_generation_bytes += StoreFiles::read_matching(&path, |name| {
            newer_checkout_file(name) && !files.0.contains_key(name)
        })
        .map_or(0, |files| {
            files.0.values().map(|(_, _, bytes, _)| bytes).sum::<u64>()
        });
        bucket_items.push(MeasuredBucketEntry {
            kind: PruneBucketKind::Checkout,
            id,
            path,
            mtime: files.modified(SNAPSHOT_DB_FILE),
            reclaimable_bytes: files.bytes(SNAPSHOT_DB_FILE),
            project_links: HashMap::new(),
            files,
        });
    }

    let mut blobs_total_before = 0;

    let mut blob_stores = Vec::new();
    for entry in blob_entries {
        let path = entry.path();
        let sample = dir_size_shared(&path, &mut seen_files);
        size_incomplete |= sample.truncated;
        blobs_total_before += sample.bytes;
        if sample.truncated {
            eprintln!("Skipped {}: incomplete blob measurement.", path.display());
            failed += 1;
            continue;
        }
        let gen_id = entry.file_name().to_string_lossy().into_owned();
        if analysis_generation_number(&gen_id)
            .is_some_and(|generation| generation > STORE_GENERATION)
        {
            newer_generation_bytes += sample.bytes;
            continue;
        }
        if incomplete_checkout {
            continue;
        }
        let Ok(files) = StoreFiles::read(&path, &[ANALYSES_DB_FILE]) else {
            eprintln!("Skipped {}: unsafe blob store.", path.display());
            failed += 1;
            continue;
        };
        if !files.has(ANALYSES_DB_FILE) {
            continue;
        }
        let Some(index) = load_blob_entries_readonly(&path.join(ANALYSES_DB_FILE))
            .ok()
            .flatten()
        else {
            eprintln!("Skipped {}: incomplete blob measurement.", path.display());
            failed += 1;
            continue;
        };
        let total_bytes = files.bytes(ANALYSES_DB_FILE);
        blob_stores.push(MeasuredBlobStore {
            gen_id,
            path,
            files,
            total_bytes,
            index,
            remove_whole_dir: false,
            orphan_rows: 0,
            reclaimable_bytes: 0,
        });
    }
    let grand_total_before =
        projects_total_before + checkouts_total_before + blobs_total_before + objects_extra_before;
    Ok(PruneInventory {
        bucket_items,
        blob_stores,
        projects_total_before,
        grand_total_before,
        newer_generation_bytes,
        size_incomplete,
        failed,
    })
}

/// Retire idle versioned indexes on the normal SQLite publication path.
pub(crate) fn prune_retired_checkouts(base: &Path) -> bool {
    let dir = base.join(CHECKOUTS_DIR);
    if check_directory(&dir).is_err() {
        return false;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    let budget = EnumerationBudget::start(CACHE_ENUM_TIME_CEILING);
    for (index, entry) in entries.enumerate() {
        if budget.exceeded() || index as u64 >= MAX_WALK_ENTRIES_PER_BUCKET {
            return false;
        }
        let Ok(entry) = entry else {
            continue;
        };
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let path = entry.path();
        let Ok(files) = StoreFiles::checkout(&path) else {
            continue;
        };
        let mut item = MeasuredBucketEntry {
            kind: PruneBucketKind::Checkout,
            id: entry.file_name().to_string_lossy().into_owned(),
            path,
            files,
            mtime: SystemTime::UNIX_EPOCH,
            reclaimable_bytes: 0,
            project_links: HashMap::new(),
        };
        let mut retired = item.files.retired_versioned();
        if item.files.has(RETIRED_DB) {
            retired.insert(RETIRED_DB.to_owned());
        }
        for db in retired {
            if retired_checkout_expired(&item.path, &db)
                && item
                    .clean_if(base, &db, true, || {
                        retired_checkout_expired(&item.path, &db)
                    })
                    .is_ok_and(|bytes| bytes > 0)
            {
                item.files.0.retain(|name, _| !store_file(name, &db));
            }
        }
    }
    true
}

fn measure_remaining_cache(base: &Path) -> Option<u64> {
    let mut seen = HashSet::new();
    let mut bytes = 0u64;
    for sub in ["projects", CHECKOUTS_DIR, BLOBS_DIR] {
        for entry in enumerate_store_sub_entries(base, sub).ok()? {
            let sample = dir_size_shared(&entry.path(), &mut seen);
            if sample.truncated {
                return None;
            }
            bytes = bytes.saturating_add(sample.bytes);
        }
    }
    let objects = base.join("objects");
    if objects.is_symlink() {
        return None;
    }
    if objects.try_exists().ok()? {
        let sample = dir_size_shared(&objects, &mut seen);
        if sample.truncated {
            return None;
        }
        bytes = bytes.saturating_add(sample.bytes);
    }
    Some(bytes)
}

fn handle_prune_filtered(
    base: &Path,
    max_age_secs: Option<u64>,
    size_budget: Option<u64>,
    force: bool,
) -> DispatchResult {
    let PruneInventory {
        mut bucket_items,
        mut blob_stores,
        projects_total_before,
        grand_total_before,
        newer_generation_bytes,
        size_incomplete,
        mut failed,
    } = match measure_prune(base) {
        Ok(inventory) => inventory,
        Err(exit) => {
            eprintln!("No cache entries were removed.");
            return exit;
        }
    };
    let all = max_age_secs.is_none() && size_budget.is_none();
    if all && force {
        for item in &bucket_items {
            if item.kind != PruneBucketKind::Checkout {
                continue;
            }
            match prune_incompatible_atlases(&item.path.join(CONTEXT_ATLAS_DIR)) {
                Ok(0) => {}
                Ok(files) => eprintln!("Removed {files} outdated atlas file(s) in {}.", item.id),
                Err(err) => {
                    failed += 1;
                    eprintln!("Skipped atlas cleanup in {}: {err}", item.id);
                }
            }
        }
    }
    let now = SystemTime::now();
    let expired = |mtime| {
        max_age_secs.is_some_and(|age| {
            now.duration_since(mtime)
                .is_ok_and(|elapsed| elapsed.as_secs() >= age)
        })
    };
    let mut projects_removed = 0usize;
    let mut retired = 0;
    let mut retired_bytes = 0;
    let mut order = Vec::new();
    let mut blocked_retired = false;
    let mut protected_bytes = newer_generation_bytes;
    let mut unverified_retired_remaining = false;
    let mut checkout_refs = CheckoutRefsMap::new();
    for (i, item) in bucket_items.iter_mut().enumerate() {
        let mut blocked = false;
        for db in item.files.retired_versioned() {
            let eligible = || {
                all || size_budget.is_some()
                    || checkout_last_use(&item.path, &db).is_ok_and(expired)
            };
            if eligible() {
                match item.clean_if(base, &db, force, eligible) {
                    Ok(bytes) => {
                        retired += 1;
                        retired_bytes += bytes;
                        if force {
                            item.files.0.retain(|name, _| !store_file(name, &db));
                        }
                        continue;
                    }
                    Err(err) => {
                        failed += 1;
                        blocked_retired = true;
                        eprintln!("Skipped busy or changed retired index {}: {err}", item.id);
                    }
                }
            }
            // A protected retired index never pushes a current index out
            // of the cache, even when the real total exceeds the cap.
            protected_bytes += item.files.bytes(&db);
            unverified_retired_remaining |= item.files.0.contains_key(&db);
        }
        let mut keep_old = item.files.0.contains_key(RETIRED_DB);
        // Readers of the unversioned index give it an empty WAL and a new
        // access time, so only its last write counts.
        if item.files.has(RETIRED_DB)
            && (all || size_budget.is_some() || expired(item.files.modified(RETIRED_DB)))
        {
            match item.clean(base, RETIRED_DB, force) {
                Ok(bytes) => {
                    keep_old = false;
                    retired += 1;
                    retired_bytes += bytes;
                    if force {
                        item.files.0.retain(|name, _| !store_file(name, RETIRED_DB));
                    }
                }
                Err(err) => {
                    failed += 1;
                    blocked_retired = true;
                    blocked = true;
                    eprintln!(
                        "Skipped busy or changed checkout {} (snapshot.db): {err}",
                        item.id
                    );
                }
            }
        }
        // Never open databases that were just retired (or would be in a preview).
        if !blob_stores.is_empty() {
            if keep_old {
                checkout_refs.insert((i, RETIRED_DB), store_refs(&item.path.join(RETIRED_DB)));
            }
            if item.files.0.contains_key(SNAPSHOT_DB_FILE) {
                checkout_refs.insert(
                    (i, SNAPSHOT_DB_FILE),
                    store_refs(&item.path.join(SNAPSHOT_DB_FILE)),
                );
            }
        }
        if !blocked && (item.kind == PruneBucketKind::Project || item.files.has(SNAPSHOT_DB_FILE)) {
            order.push(i);
        }
    }
    if unverified_retired_remaining {
        // A kept retired index can reference shared seeds. Protect those
        // stores without reading the index and changing its last-use time.
        let current = generation_segment();
        protected_bytes += blob_stores
            .iter()
            .filter(|blob| blob.gen_id != current)
            .map(|blob| blob.total_bytes)
            .sum::<u64>();
        blob_stores.clear();
        checkout_refs.clear();
    }
    let eviction_total = grand_total_before.saturating_sub(protected_bytes);
    // A busy current store or seed generation cannot fund eviction.
    // Probe without creating lock files. Removal still needs its own locks.
    let mut blocked_current = false;
    let mut blocked_blobs = false;
    if size_budget.is_some_and(|budget| eviction_total.saturating_sub(retired_bytes) > budget) {
        order.retain(|&i| {
            let item = &bucket_items[i];
            if let Err(err) = item.clean(base, SNAPSHOT_DB_FILE, false) {
                blocked_current = true;
                failed += 1;
                eprintln!("Skipped busy or changed bucket {}: {err}", item.id);
                return false;
            }
            true
        });
        blob_stores.retain(|blob| {
            let path = crate::snapshot::blobs_generation_lock_path_in(base, &blob.gen_id);
            if let Err(err) = clean_lock(&path, false) {
                blocked_blobs = true;
                failed += 1;
                eprintln!("Skipped blob store {}: {err}", blob.gen_id);
                return false;
            }
            true
        });
    }
    order.sort_by_key(|&i| (bucket_items[i].mtime, &bucket_items[i].path));
    // The age filter applies whether or not the size limit can be met.
    let mut gone: Vec<usize> = order
        .iter()
        .copied()
        .filter(|&i| all || expired(bucket_items[i].mtime))
        .collect();
    let mut estimate = |gone: &[usize]| {
        let removed = gone.iter().copied().collect();
        let (project_bytes, _) = retained_project_size(&bucket_items, &removed);
        let mut remaining = eviction_total.saturating_sub(retired_bytes);
        remaining = remaining.saturating_sub(projects_total_before.saturating_sub(project_bytes));
        for &idx in gone {
            let item = &bucket_items[idx];
            if item.kind == PruneBucketKind::Checkout {
                remaining = remaining.saturating_sub(item.reclaimable_bytes);
            }
        }
        // Unknown references pin the entire shared store. Removing the
        // unreadable checkout itself can make its rows collectible again.
        if let Ok(refs) = collect_live_refs_by_gen(&checkout_refs, &removed) {
            for blob in &mut blob_stores {
                blob.recompute_for_refs(&refs);
                remaining = remaining.saturating_sub(blob.reclaimable_bytes);
            }
        }
        remaining
    };
    let mut unreachable = false;
    if let Some(budget) = size_budget
        && estimate(&gone) > budget
    {
        let minimum = estimate(&order);
        if minimum > budget {
            unreachable = true;
            if max_age_secs.is_none() {
                gone.clone_from(&order);
                eprintln!(
                    "Cannot meet --max-size: at least {} would remain after removing all available indexes.",
                    format_size(minimum),
                );
            } else {
                eprintln!(
                    "Cannot meet --max-size: at least {} would remain. Keeping indexes newer than --older-than.",
                    format_size(minimum),
                );
            }
            if blocked_retired {
                eprintln!(
                    "Busy or changed retired indexes could not be removed. Retry later when they are free."
                );
            }
            if blocked_current {
                eprintln!(
                    "Some current indexes are in use or changed during cleanup. Retry when they are free."
                );
            }
            if blocked_blobs {
                eprintln!("Shared blob stores are busy. Retry later when they are free.");
            }
            if !blocked_retired && !blocked_current && !blocked_blobs {
                eprintln!(
                    "Preserved context-atlas data, payloads and other retained files count toward the budget. Raise --max-size or review {}.",
                    base.display()
                );
            }
        } else {
            // Start from the smallest possible cache and keep what fits, newest
            // first. One large store then never costs the others for nothing.
            // An unreadable store comes last: it needs a new scan anyway, and
            // its unknown references pin every shared row.
            let mut used = minimum;
            let everything = order.iter().copied().collect();
            let (_, mut kept_project_links) = retained_project_size(&bucket_items, &everything);
            let mut live = collect_live_refs_by_gen(&checkout_refs, &everything).ok();
            let rows: Vec<_> = blob_stores
                .iter()
                .map(|blob| (&blob.gen_id, blob.total_bytes, blob.index.bytes_by_ref()))
                .collect();
            let refs = |i| checkout_refs.get(&(i, SNAPSHOT_DB_FILE));
            order.sort_by_key(|&i| {
                let item = &bucket_items[i];
                let unreadable = refs(i).is_some_and(|refs| refs.is_err());
                (unreadable, std::cmp::Reverse(item.mtime), &item.path)
            });
            for &i in order.iter().filter(|&&i| !expired(bucket_items[i].mtime)) {
                // Rows that stay for another store cost nothing again.
                let added: u64 = match (&live, refs(i)) {
                    (None, _) | (_, None) => 0,
                    (Some(live), Some(Err(_))) => rows
                        .iter()
                        .map(|(gen_id, total, sizes)| {
                            let kept = live.get(*gen_id).into_iter().flatten();
                            let kept: u64 = kept.filter_map(|pair| sizes.get(pair)).sum();
                            total.saturating_sub(kept)
                        })
                        .sum(),
                    (Some(live), Some(Ok((generation, refs)))) => {
                        let kept = live.get(generation);
                        rows.iter()
                            .filter(|(gen_id, ..)| *gen_id == generation)
                            .flat_map(|(.., sizes)| {
                                refs.iter()
                                    .filter(|&pair| !kept.is_some_and(|kept| kept.contains(pair)))
                                    .filter_map(|pair| sizes.get(pair))
                            })
                            .sum()
                    }
                };
                let item = &bucket_items[i];
                let link_bytes: u64 = item
                    .project_links
                    .iter()
                    .filter(|(identity, _)| !kept_project_links.contains(*identity))
                    .map(|(_, size)| *size)
                    .sum();
                let cost = item.reclaimable_bytes + added + link_bytes;
                if used + cost > budget {
                    gone.push(i);
                    continue;
                }
                used += cost;
                kept_project_links.extend(item.project_links.keys().cloned());
                match refs(i) {
                    Some(Err(_)) => live = None,
                    Some(Ok((generation, refs))) => {
                        if let Some(live) = &mut live {
                            let kept = live.entry(generation.clone()).or_default();
                            kept.extend(refs.iter().cloned());
                        }
                    }
                    None => {}
                }
            }
            gone.sort_by_key(|&i| (bucket_items[i].mtime, &bucket_items[i].path));
        }
    }
    let mut removed = HashSet::new();
    let mut checkouts_removed = 0;
    let mut checkout_bytes = 0;
    for &idx in &gone {
        let item = &bucket_items[idx];
        match item.clean(base, SNAPSHOT_DB_FILE, force) {
            Ok(_) if item.kind == PruneBucketKind::Project => {
                removed.insert(idx);
                projects_removed += 1;
            }
            Ok(bytes) => {
                removed.insert(idx);
                checkouts_removed += 1;
                checkout_bytes += bytes;
            }
            Err(err) => {
                failed += 1;
                eprintln!("Skipped busy or changed bucket {}: {err}", item.id);
            }
        }
    }
    let (project_bytes, _) = retained_project_size(&bucket_items, &removed);
    let project_bytes = projects_total_before.saturating_sub(project_bytes);
    let mut blobs_cleaned = 0;
    let mut blobs_rows_removed = 0;
    let mut blob_estimate = 0;
    match collect_live_refs_by_gen(&checkout_refs, &removed) {
        Err(errors) => {
            for err in errors {
                eprintln!("Keeping shared blob rows: {err}");
                failed += 1;
            }
        }
        Ok(retained_refs) => {
            for blob in &mut blob_stores {
                blob.recompute_for_refs(&retained_refs);
                if !blob.remove_whole_dir && blob.orphan_rows == 0 {
                    continue;
                }
                match blob.clean(base, force) {
                    Ok((rows, _)) => {
                        blobs_cleaned += 1;
                        blobs_rows_removed += rows;
                        blob_estimate += blob.reclaimable_bytes;
                    }
                    Err(err) => {
                        failed += 1;
                        eprintln!("Skipped blob store {}: {err}", blob.gen_id);
                    }
                }
            }
        }
    }
    eprintln!(
        "Cache total before prune: {}.",
        format_size_sample(DirSizeSample {
            bytes: grand_total_before,
            truncated: size_incomplete,
        })
    );
    if !force {
        eprintln!("Dry-run prune plan:");
    }
    eprintln!(
        "  projects: {} ({})",
        projects_removed,
        format_size(project_bytes)
    );
    eprintln!(
        "  checkouts: {} retired stores ({}), {} current ({})",
        retired,
        format_size(retired_bytes),
        checkouts_removed,
        format_size(checkout_bytes)
    );
    eprintln!(
        "  blobs: {} store(s), {} orphaned seed(s) (~{})",
        blobs_cleaned,
        blobs_rows_removed,
        format_size(blob_estimate)
    );
    if projects_removed + retired + checkouts_removed + blobs_cleaned == 0
        && !unreachable
        && failed == 0
        && !all
        && !(force && size_budget.is_some())
    {
        println!("Nothing to clean (no entries match criteria).");
        return DispatchResult::Exit(0);
    }
    let planned = project_bytes + checkout_bytes + retired_bytes + blob_estimate;
    eprintln!(
        "Total reclaimable: ~{} (estimated remaining: ~{})",
        format_size(planned),
        format_size(grand_total_before.saturating_sub(planned))
    );
    if !force {
        eprintln!("Use --force to skip this confirmation.");
        return DispatchResult::Exit(1);
    }
    let mut reclaimed_locks = 0usize;
    let locks_dir = base.join("locks");
    if locks_dir.exists()
        && let Ok(entries) = crate::fs_utils::read_dir_within(base, &locks_dir)
    {
        for entry in entries.flatten().take(MAX_WALK_ENTRIES_PER_BUCKET as usize) {
            let path = entry.path();
            if owns_lock(&path)
                && check_lock_path(&path).is_ok()
                && reclaim_dead_lock_metadata(&path).unwrap_or(false)
            {
                reclaimed_locks += 1;
            }
        }
    }

    if (projects_removed > 0 || all)
        && let Err(err) = sweep_removed_objects(base)
    {
        eprintln!("Shared snapshot cleanup failed after removing views: {err}");
        failed += 1;
    }

    let remaining = measure_remaining_cache(base);
    match remaining {
        Some(bytes) => {
            eprintln!("Cache total after prune: {}.", format_size(bytes));
            if let Some(budget) = size_budget
                && bytes > budget
            {
                eprintln!(
                    "Cache size remains above budget ({bytes} bytes > {budget} bytes). \
                     Retry after active work finishes or raise --max-size."
                );
                failed += 1;
            }
        }
        None => {
            eprintln!("Cannot verify cache size after prune: incomplete measurement.");
            failed += 1;
        }
    }
    let freed = remaining.filter(|_| !size_incomplete).map_or_else(
        || "unknown".to_owned(),
        |bytes| format_size(grand_total_before.saturating_sub(bytes)),
    );
    if reclaimed_locks > 0 {
        eprintln!(
            "Cleared dead-owner metadata from {} lock file(s).",
            reclaimed_locks
        );
    }

    println!(
        "Cleaned {} project(s), {retired} retired store(s), {} current checkout(s), {} blob store(s){}, freed {}.",
        projects_removed,
        checkouts_removed,
        blobs_cleaned,
        if blobs_rows_removed > 0 {
            format!(" ({} orphaned seed(s))", blobs_rows_removed)
        } else {
            String::new()
        },
        freed,
    );

    if failed == 0 {
        DispatchResult::Exit(0)
    } else {
        DispatchResult::Exit(1)
    }
}

fn is_blank_project_selector(proj: &Path) -> bool {
    proj.as_os_str().is_empty() || proj.to_string_lossy().trim().is_empty()
}

fn known_cache_bucket_ids(projects_dir: &Path) -> Vec<String> {
    let entries = match fs::read_dir(projects_dir) {
        Ok(entries) => entries,
        Err(_) => return Vec::new(),
    };
    let mut ids = Vec::new();
    visit_cache_bucket_entries(entries, None, |entry| {
        ids.push(entry.file_name().to_string_lossy().into_owned());
    });
    ids.sort();
    ids
}

fn format_unknown_project_refusal(requested: &Path, known_buckets: &[String]) -> String {
    let mut msg = format!(
        "Refusing cache clean: no cache bucket for project '{}'.\nNo cache entries were removed.",
        requested.display()
    );
    if known_buckets.is_empty() {
        msg.push_str("\nKnown cache buckets: (none)");
    } else {
        msg.push_str("\nKnown cache buckets:");
        for id in known_buckets {
            msg.push_str("\n  ");
            msg.push_str(id);
        }
    }
    msg
}

fn handle_clean_project(
    proj: &Path,
    projects_dir: &Path,
    all: bool,
    force: bool,
) -> DispatchResult {
    if is_blank_project_selector(proj) {
        eprintln!(
            "Refusing empty --project. Pass an explicit project directory; an empty string is not cwd."
        );
        eprintln!("No cache entries were removed.");
        return DispatchResult::Exit(2);
    }

    let proj_path = if proj.is_relative() {
        std::env::current_dir().unwrap_or_default().join(proj)
    } else {
        proj.to_path_buf()
    };
    let cache_dir = project_cache_dir(&proj_path);
    let store_dir = checkout_dir(&proj_path);
    let cache_exists = cache_dir.exists()
        || (!cache_base_dir().is_relative()
            && crate::snapshot::validate_cache_base_for_root(&proj_path).is_ok()
            && StoreFiles::checkout(&store_dir).is_ok_and(|files| !files.0.is_empty()));
    let atlas_root = atlas_dir_for_project(&proj_path);
    let atlas_runs = atlas_root.join(CONTEXT_ATLAS_RUNS_DIR);
    let atlas_runs_exist = checked_task_atlas_runs(&atlas_root).unwrap_or(false);
    if !cache_exists && !atlas_runs_exist {
        eprintln!(
            "{}",
            format_unknown_project_refusal(&proj_path, &known_cache_bucket_ids(projects_dir))
        );
        return DispatchResult::Exit(2);
    }
    if cache_dir.is_symlink()
        || cache_dir.parent().is_some_and(Path::is_symlink)
        || store_dir.is_symlink()
        || store_dir.parent().is_some_and(Path::is_symlink)
    {
        eprintln!("Refusing unsafe cache directory.");
        return DispatchResult::Exit(2);
    }
    if cache_dir.exists()
        && let Err(err) = ensure_inactive_bucket(&cache_dir)
    {
        eprintln!(
            "Cannot safely clean cache for {}: {err}. No cache entries were removed.",
            proj_path.display()
        );
        return DispatchResult::Exit(2);
    }
    let relative_namespace = cache_base_dir().is_relative();
    let mut checkout_files = RemovalFiles::default();
    let retire_store = cache_exists
        && !relative_namespace
        && store_dir.is_dir()
        && crate::snapshot::validate_cache_base_for_root(&proj_path).is_ok();
    let measured = if retire_store {
        checkout_files.measure(&store_dir, true);
        let Ok(files) = StoreFiles::checkout(&store_dir) else {
            eprintln!("Incomplete checkout inventory.");
            return DispatchResult::Exit(2);
        };
        files
    } else {
        StoreFiles::default()
    };
    let views = if relative_namespace && cache_exists {
        match relative_cache_views(&cache_dir, &proj_path) {
            Ok(views) => views,
            Err(err) => {
                eprintln!("Cannot safely enumerate relative cache views: {err}");
                return DispatchResult::Exit(2);
            }
        }
    } else if cache_dir.exists() {
        let Ok(stamp) = project_revision(&cache_dir) else {
            eprintln!("Incomplete project inventory.");
            return DispatchResult::Exit(2);
        };
        vec![(cache_dir.clone(), stamp)]
    } else {
        Vec::new()
    };
    for (path, _) in &views {
        checkout_files.measure(path, false);
    }
    if checkout_files.truncated {
        eprintln!("Incomplete cache measurement.");
        return DispatchResult::Exit(2);
    }
    let lock_path = crate::snapshot::project_cache_lock_path(&proj_path);
    let checkout_id = crate::snapshot::project_cache_id(&proj_path);
    let activity_path = crate::snapshot::checkout_activity_path(&cache_base_dir(), &checkout_id);
    let old_lock_path = cache_base_dir()
        .join("locks")
        .join(format!("{checkout_id}.lock"));
    let task_keep = if all { 0 } else { TASK_ATLAS_KEEP_LAST };
    if cache_exists {
        let Ok(_activity) = clean_lock(&activity_path, force) else {
            eprintln!("Skipped active checkout.");
            return DispatchResult::Exit(2);
        };
        let Ok(cache_lock) = clean_lock(&lock_path, force) else {
            eprintln!("Skipped busy project cache.");
            return DispatchResult::Exit(2);
        };
        if cache_dir.is_symlink()
            || cache_dir.parent().is_some_and(Path::is_symlink)
            || (cache_dir.exists() && ensure_inactive_bucket(&cache_dir).is_err())
            || views.iter().any(|(path, stamp)| {
                path.is_symlink() || project_revision(path).ok() != Some(*stamp)
            })
        {
            eprintln!("Skipped active or changed project.");
            return DispatchResult::Exit(2);
        }
        if retire_store {
            let retire = || -> io::Result<()> {
                let legacy = measured.has(RETIRED_DB);
                let retired = measured.retired_versioned();
                let current = measured.has(SNAPSHOT_DB_FILE);
                let _old_lock = if legacy {
                    clean_lock(&old_lock_path, force)?
                } else {
                    None
                };
                let _old_lease = if legacy {
                    checkout_lease(&store_dir, true, force)?
                } else {
                    None
                };
                let _lease = if current || !retired.is_empty() {
                    checkout_lease(&store_dir, false, force)?
                } else {
                    None
                };
                ensure_inactive_bucket(&store_dir)?;
                measured.unchanged_checkout(&store_dir)?;
                if force {
                    for db in retired
                        .iter()
                        .map(String::as_str)
                        .chain(legacy.then_some(RETIRED_DB))
                        .chain(current.then_some(SNAPSHOT_DB_FILE))
                    {
                        if snapshot_db_generation(db)
                            .is_some_and(|generation| generation > STORE_GENERATION)
                            && !database_missing(&store_dir, db)
                        {
                            return Err(changed());
                        }
                        StoreFiles::remove(&store_dir, db)?;
                    }
                }
                Ok(())
            };
            if let Err(err) = retire() {
                eprintln!("Skipped busy or changed checkout: {err}");
                return DispatchResult::Exit(2);
            }
        }
        let reclaimable = checkout_files.reclaimable();
        if !force {
            eprintln!(
                "Will remove cache for {} ({}).",
                proj_path.display(),
                format_size_sample(reclaimable)
            );
        }
        if force {
            for (path, _) in &views {
                if let Err(err) = remove_view(path) {
                    eprintln!("Failed to remove {}: {err}", path.display());
                    return DispatchResult::Exit(1);
                }
            }
            drop(cache_lock);
            let mut freed = reclaimable;
            let base = if relative_namespace {
                Some(cache_dir.as_path())
            } else {
                cache_dir.parent().and_then(Path::parent)
            };
            let Some(base) = base else {
                eprintln!("Cannot locate shared snapshot cache namespace.");
                return DispatchResult::Exit(1);
            };
            match sweep_removed_objects(base) {
                Ok(bytes) => freed.bytes = freed.bytes.saturating_add(bytes),
                Err(err) => {
                    eprintln!("Shared snapshot cleanup failed after removing views: {err}");
                    return DispatchResult::Exit(1);
                }
            }
            println!(
                "Removed cache for {} (freed {})",
                proj_path.display(),
                format_size_sample(freed)
            );
        }
    }
    if !force {
        if atlas_runs_exist {
            if all {
                eprintln!(
                    "Will remove every context-atlas task run under {} (project and scope atlases stay).",
                    atlas_runs.display()
                );
            } else {
                eprintln!(
                    "Will keep the newest {task_keep} context-atlas task runs under {} (project and scope atlases stay).",
                    atlas_runs.display()
                );
            }
        }
        eprintln!("Use --force to skip this confirmation.");
        return DispatchResult::Exit(1);
    }
    if atlas_runs_exist {
        if let Err(err) = prune_project_task_atlases(&proj_path, task_keep) {
            eprintln!(
                "Failed to prune context-atlas task runs for {}: {err}.",
                proj_path.display()
            );
            return DispatchResult::Exit(1);
        }
        if all {
            println!(
                "Removed context-atlas task runs for {} (project and scope atlases kept).",
                proj_path.display()
            );
        } else {
            println!(
                "Pruned context-atlas task runs for {} to the newest {task_keep}.",
                proj_path.display()
            );
        }
    }
    DispatchResult::Exit(0)
}

/// Only remove names produced by snapshot publication. In particular,
/// config.toml, suppressions, feedback and unknown user files survive when
/// `LOCT_CACHE_DIR=.loctree` places derived data beside project configuration.
fn relative_cache_views(
    namespace: &Path,
    project: &Path,
) -> io::Result<Vec<(PathBuf, SystemTime)>> {
    let current_scan = Snapshot::git_context_for(project).scan_id;
    let mut candidates = Vec::new();
    // Enumerate the CLI project's own relative snapshot-cache directory.
    // nosemgrep: rust.actix.path-traversal.tainted-path.tainted-path
    for (count, entry) in fs::read_dir(namespace)?.enumerate() {
        if count as u64 >= MAX_WALK_ENTRIES_PER_BUCKET {
            return Err(std::io::Error::other(
                "relative cache enumeration budget exceeded",
            ));
        }
        let entry = entry?;
        let file_type = entry.file_type()?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let owned_file = matches!(
            name,
            "snapshot.json"
                | "snapshot.view.json"
                | crate::snapshot_db::REUSE_FENCE_FILE
                | "snapshot.used"
                | "analysis.json"
                | "findings.json"
                | "agent.json"
                | "manifest.json"
                | "report.sarif"
                | "dead.json"
                | "handlers.json"
                | "circular.json"
                | "py_races.json"
                | "report.html"
        );
        let historical_scan = name.rsplit_once('@').is_some_and(|(_, sha)| {
            sha.len() >= 7 && sha.bytes().all(|byte| byte.is_ascii_hexdigit())
        });
        let owned_dir =
            name == "latest" || current_scan.as_deref() == Some(name) || historical_scan;
        if (file_type.is_file() && owned_file) || (file_type.is_dir() && owned_dir) {
            let path = entry.path();
            candidates.push((path.clone(), project_revision(&path)?));
        }
    }
    // Enumeration must finish before the first mutation.
    Ok(candidates)
}

/// Acquire non-blocking exclusive locks for every global cache bucket, in
/// deterministic path order. On the first failure, previously acquired locks
/// are released automatically when the local `Vec` is dropped.
#[cfg(test)]
use crate::snapshot::{SnapshotCacheLockError, try_acquire_snapshot_cache_lock_for_bucket_id};
#[cfg(test)]
fn try_lock_global_cache_buckets(
    entries: &[std::fs::DirEntry],
) -> Result<Vec<SnapshotCacheLock>, (String, SnapshotCacheLockError)> {
    let mut ordered: Vec<&std::fs::DirEntry> = entries.iter().collect();
    ordered.sort_by_key(|entry| entry.path());

    let mut locks = Vec::with_capacity(ordered.len());
    for entry in ordered {
        let bucket_id = entry.file_name().to_string_lossy().into_owned();
        match try_acquire_snapshot_cache_lock_for_bucket_id(&bucket_id) {
            Ok(lock) => locks.push(lock),
            Err(err) => return Err((bucket_id, err)),
        }
    }
    Ok(locks)
}

#[derive(Debug, PartialEq, Eq)]
struct CacheBucketRow {
    org_repo: String,
    project_path: String,
    size_bytes: u64,
    /// True when an entry/time ceiling or filesystem error made the size walk
    /// incomplete: `size_bytes` is a lower bound, rendered with a `≥` prefix.
    truncated: bool,
    meta: String,
}

#[derive(Clone, Debug)]
struct CacheSnapshotRecord {
    metadata: SnapshotMetadata,
    modified_at: SystemTime,
    is_latest_pointer: bool,
}

#[derive(Debug, Default)]
struct CacheBucketStats {
    size_bytes: u64,
    truncated: bool,
    snapshots: Vec<CacheSnapshotRecord>,
}

struct CombinedBucketRow {
    row: CacheBucketRow,
    projects_bytes: u64,
    checkouts_bytes: u64,
}

fn collect_combined_bucket_row(
    bucket_id: &str,
    project_dir: Option<&Path>,
    checkout_dir: Option<&Path>,
    budget: Option<&EnumerationBudget>,
    seen: &mut HashSet<FileIdentity>,
) -> CombinedBucketRow {
    let mut snapshots = Vec::new();
    let mut projects_bytes = 0u64;
    let mut checkouts_bytes = 0u64;
    let mut truncated = false;

    if let Some(proj_dir) = project_dir {
        let stats = collect_cache_bucket_stats_entries_shared(
            walkdir::WalkDir::new(proj_dir),
            proj_dir,
            budget,
            seen,
        );
        projects_bytes = stats.size_bytes;
        truncated |= stats.truncated;
        snapshots = stats.snapshots;
    }

    if let Some(co_dir) = checkout_dir {
        let sample = dir_size_shared(co_dir, seen);
        checkouts_bytes = sample.bytes;
        truncated |= sample.truncated;
        if snapshots.is_empty()
            && let StoreInspection::Healthy { metadata } =
                CheckoutStore::inspect_readonly_at(&co_dir.join(SNAPSHOT_DB_FILE))
        {
            let modified_at = entry_effective_mtime(co_dir, Some(SNAPSHOT_DB_FILE))
                .unwrap_or(SystemTime::UNIX_EPOCH);
            snapshots.push(CacheSnapshotRecord {
                metadata: *metadata,
                modified_at,
                is_latest_pointer: false,
            });
        }
    }

    let effective = effective_bucket_snapshots(&snapshots);
    let project_path =
        select_project_path(&effective).unwrap_or_else(|| "(unknown path)".to_string());
    let org_repo = resolve_org_repo_label(&effective, bucket_id, &project_path);
    let meta = format_cache_meta(&effective);

    CombinedBucketRow {
        row: CacheBucketRow {
            org_repo,
            project_path,
            size_bytes: projects_bytes.saturating_add(checkouts_bytes),
            truncated,
            meta,
        },
        projects_bytes,
        checkouts_bytes,
    }
}

#[cfg(test)]
fn collect_cache_bucket_row(
    bucket_id: &str,
    bucket_dir: &Path,
    budget: Option<&EnumerationBudget>,
) -> CacheBucketRow {
    collect_cache_bucket_row_shared(bucket_id, bucket_dir, budget, &mut HashSet::new())
}

#[cfg(test)]
fn collect_cache_bucket_row_shared(
    bucket_id: &str,
    bucket_dir: &Path,
    budget: Option<&EnumerationBudget>,
    seen: &mut HashSet<FileIdentity>,
) -> CacheBucketRow {
    let stats = collect_cache_bucket_stats_entries_shared(
        walkdir::WalkDir::new(bucket_dir),
        bucket_dir,
        budget,
        seen,
    );
    let snapshots = effective_bucket_snapshots(&stats.snapshots);
    let project_path =
        select_project_path(&snapshots).unwrap_or_else(|| "(unknown path)".to_string());
    let org_repo = resolve_org_repo_label(&snapshots, bucket_id, &project_path);
    let meta = format_cache_meta(&snapshots);

    CacheBucketRow {
        org_repo,
        project_path,
        size_bytes: stats.size_bytes,
        truncated: stats.truncated,
        meta,
    }
}

/// Test entry-point for injecting traversal/metadata failures.
#[cfg(test)]
fn collect_cache_bucket_stats_entries(
    entries: impl IntoIterator<Item = walkdir::Result<walkdir::DirEntry>>,
    bucket_dir: &Path,
    budget: Option<&EnumerationBudget>,
) -> CacheBucketStats {
    collect_cache_bucket_stats_entries_shared(entries, bucket_dir, budget, &mut HashSet::new())
}

fn collect_cache_bucket_stats_entries_shared(
    entries: impl IntoIterator<Item = walkdir::Result<walkdir::DirEntry>>,
    bucket_dir: &Path,
    budget: Option<&EnumerationBudget>,
    seen: &mut HashSet<FileIdentity>,
) -> CacheBucketStats {
    let mut size_bytes: u64 = 0;
    let mut walked: u64 = 0;
    let mut truncated = false;
    let mut snapshots = Vec::new();

    for entry in entries {
        walked += 1;
        if walked > MAX_WALK_ENTRIES_PER_BUCKET || budget.is_some_and(EnumerationBudget::exceeded) {
            truncated = true;
            break;
        }

        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => {
                truncated = true;
                continue;
            }
        };
        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(_) => {
                truncated = true;
                continue;
            }
        };

        if !metadata.is_file() {
            continue;
        }

        let Ok((identity, _)) = file_identity_and_links(entry.path(), &metadata) else {
            truncated = true;
            continue;
        };
        if seen.len() as u64 >= MAX_WALK_ENTRIES_PER_BUCKET && !seen.contains(&identity) {
            truncated = true;
            break;
        }
        if seen.insert(identity) {
            size_bytes = size_bytes.saturating_add(metadata.len());
        }

        if entry.file_name().to_str() != Some("snapshot.json") {
            continue;
        }

        let modified_at = match metadata.modified() {
            Ok(modified_at) => modified_at,
            Err(_) => {
                truncated = true;
                continue;
            }
        };
        if let Some(snapshot) = read_snapshot_record(entry.path(), bucket_dir, modified_at) {
            snapshots.push(snapshot);
        }
    }

    CacheBucketStats {
        size_bytes,
        truncated,
        snapshots,
    }
}

fn read_snapshot_record(
    snapshot_path: &Path,
    bucket_dir: &Path,
    modified_at: SystemTime,
) -> Option<CacheSnapshotRecord> {
    let metadata =
        match read_snapshot_metadata_bounded(snapshot_path, MAX_SNAPSHOT_METADATA_PARSE_BYTES) {
            SnapshotMetadataRead::Parsed(metadata) => *metadata,
            SnapshotMetadataRead::OversizeSkipped { .. } | SnapshotMetadataRead::Unreadable => {
                return None;
            }
        };
    let is_latest_pointer = snapshot_path
        .parent()
        .and_then(Path::file_name)
        .and_then(|segment| segment.to_str())
        == Some("latest")
        && snapshot_path
            .parent()
            .and_then(Path::parent)
            .is_some_and(|parent| parent == bucket_dir);

    Some(CacheSnapshotRecord {
        metadata,
        modified_at,
        is_latest_pointer,
    })
}

fn effective_bucket_snapshots(snapshots: &[CacheSnapshotRecord]) -> Vec<&CacheSnapshotRecord> {
    let actual: Vec<_> = snapshots
        .iter()
        .filter(|snapshot| !snapshot.is_latest_pointer)
        .collect();
    if actual.is_empty() {
        snapshots.iter().collect()
    } else {
        actual
    }
}

fn select_project_path(snapshots: &[&CacheSnapshotRecord]) -> Option<String> {
    snapshots
        .iter()
        .flat_map(|snapshot| snapshot.metadata.roots.iter())
        .map(|root| root.trim())
        .filter(|root| !root.is_empty())
        .map(str::to_string)
        .min_by(compare_root_display)
}

fn compare_root_display(left: &String, right: &String) -> Ordering {
    path_depth(left)
        .cmp(&path_depth(right))
        .then_with(|| left.len().cmp(&right.len()))
        .then_with(|| left.cmp(right))
}

fn path_depth(path: &str) -> usize {
    Path::new(path).components().count()
}

fn resolve_org_repo_label(
    snapshots: &[&CacheSnapshotRecord],
    bucket_id: &str,
    project_path: &str,
) -> String {
    snapshots
        .iter()
        .filter_map(|snapshot| option_str(&snapshot.metadata.git_owner_repo))
        .max_by(|left, right| compare_option_str(left, right))
        .map(str::to_string)
        .or_else(|| {
            snapshots
                .iter()
                .filter_map(|snapshot| option_str(&snapshot.metadata.git_repo))
                .max_by(|left, right| compare_option_str(left, right))
                .map(|repo| format!("unknown/{repo}"))
        })
        .or_else(|| fallback_local_org_repo(project_path))
        .unwrap_or_else(|| format!("unknown/{bucket_id}"))
}

fn fallback_local_org_repo(project_path: &str) -> Option<String> {
    if project_path == "(unknown path)" {
        return None;
    }

    let repo_name = Path::new(project_path)
        .file_name()
        .and_then(|segment| segment.to_str())
        .map(str::trim)
        .filter(|segment| !segment.is_empty())?;

    Some(format!("local/{repo_name}"))
}

fn format_cache_meta(snapshots: &[&CacheSnapshotRecord]) -> String {
    if snapshots.is_empty() {
        return "scans 0; latest unknown; schema unknown".to_string();
    }

    let root_count = distinct_non_empty_values(
        snapshots
            .iter()
            .flat_map(|snapshot| snapshot.metadata.roots.iter())
            .map(|root| root.as_str()),
    )
    .len();
    let branch_count = distinct_non_empty_values(
        snapshots
            .iter()
            .filter_map(|snapshot| option_str(&snapshot.metadata.git_branch)),
    )
    .len();
    let schemas = distinct_non_empty_values(
        snapshots
            .iter()
            .filter_map(|snapshot| non_empty_str(snapshot.metadata.schema_version.as_str())),
    );
    let latest = snapshots
        .iter()
        .copied()
        .max_by(|a, b| compare_snapshot_records(a, b))
        .expect("snapshots is non-empty");

    let mut parts = vec![format!("scans {}", snapshots.len())];
    if root_count > 1 {
        parts.push(format!("roots {root_count}"));
    }
    if branch_count > 1 {
        parts.push(format!("branches {branch_count}"));
    }
    parts.push(format!("latest {}", latest_timestamp(latest)));
    if let Some(reference) = format_git_reference(latest) {
        parts.push(format!("ref {reference}"));
    }
    parts.push(format_schema_meta(&schemas, latest));

    parts.join("; ")
}

fn distinct_non_empty_values<'a>(values: impl IntoIterator<Item = &'a str>) -> BTreeSet<&'a str> {
    values
        .into_iter()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .collect()
}

fn compare_snapshot_records(left: &CacheSnapshotRecord, right: &CacheSnapshotRecord) -> Ordering {
    left.modified_at
        .cmp(&right.modified_at)
        .then_with(|| {
            non_empty_str(left.metadata.generated_at.as_str())
                .cmp(&non_empty_str(right.metadata.generated_at.as_str()))
        })
        .then_with(|| {
            option_str(&left.metadata.git_scan_id).cmp(&option_str(&right.metadata.git_scan_id))
        })
        .then_with(|| {
            select_first_root(left.metadata.roots.as_slice())
                .cmp(&select_first_root(right.metadata.roots.as_slice()))
        })
}

fn select_first_root(roots: &[String]) -> Option<&str> {
    roots
        .iter()
        .map(String::as_str)
        .map(str::trim)
        .find(|root| !root.is_empty())
}

fn latest_timestamp(snapshot: &CacheSnapshotRecord) -> String {
    non_empty_str(snapshot.metadata.generated_at.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| format_system_time(snapshot.modified_at))
}

fn format_system_time(timestamp: SystemTime) -> String {
    OffsetDateTime::from(timestamp)
        .format(&Iso8601::DEFAULT)
        .unwrap_or_else(|_| "unknown".to_string())
}

fn format_git_reference(snapshot: &CacheSnapshotRecord) -> Option<String> {
    match (
        option_str(&snapshot.metadata.git_branch),
        option_str(&snapshot.metadata.git_commit),
    ) {
        (Some(branch), Some(commit)) => Some(format!("{branch}@{commit}")),
        (Some(branch), None) => Some(branch.to_string()),
        (None, Some(commit)) => Some(commit.to_string()),
        (None, None) => None,
    }
}

fn format_schema_meta(schemas: &BTreeSet<&str>, latest_snapshot: &CacheSnapshotRecord) -> String {
    match schemas.len() {
        0 => "schema unknown".to_string(),
        1 => format!("schema {}", schemas.iter().next().expect("single schema")),
        count => {
            let latest_schema = non_empty_str(latest_snapshot.metadata.schema_version.as_str())
                .unwrap_or("unknown");
            format!("schema {latest_schema} (+{} more)", count - 1)
        }
    }
}

fn non_empty_str(value: &str) -> Option<&str> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

fn option_str(value: &Option<String>) -> Option<&str> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn compare_option_str(left: &str, right: &str) -> Ordering {
    path_depth(left)
        .cmp(&path_depth(right))
        .then_with(|| left.len().cmp(&right.len()))
        .then_with(|| left.cmp(right))
}

/// Calculate the size of a directory with an explicit lower-bound marker.
fn dir_size(path: &std::path::Path) -> DirSizeSample {
    dir_size_shared(path, &mut HashSet::new())
}

#[cfg(any(unix, windows))]
type FileIdentity = (u64, u64);
#[cfg(not(any(unix, windows)))]
type FileIdentity = std::path::PathBuf;

#[cfg(unix)]
fn file_identity_and_links(
    _path: &Path,
    metadata: &fs::Metadata,
) -> io::Result<(FileIdentity, u64)> {
    use std::os::unix::fs::MetadataExt;
    Ok(((metadata.dev(), metadata.ino()), metadata.nlink()))
}

#[cfg(windows)]
fn file_identity_and_links(
    path: &Path,
    metadata: &fs::Metadata,
) -> io::Result<(FileIdentity, u64)> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};

    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::other("cache entry is a reparse point"));
    }
    let file = fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let info = winapi_util::file::information(&file)?;
    if info.file_attributes() & u64::from(FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
        return Err(io::Error::other("cache entry is a reparse point"));
    }
    if info.file_index() == 0 || info.number_of_links() == 0 {
        return Err(io::Error::other("cache file identity is unavailable"));
    }
    Ok((
        (info.volume_serial_number(), info.file_index()),
        info.number_of_links(),
    ))
}

#[cfg(not(any(unix, windows)))]
fn file_identity_and_links(
    path: &Path,
    _metadata: &fs::Metadata,
) -> io::Result<(FileIdentity, u64)> {
    Ok((path.to_path_buf(), 1))
}

fn walk_bucket_files(path: &Path, mut visit: impl FnMut(&Path, &fs::Metadata)) -> bool {
    let mut truncated = false;
    for (walked, entry) in walkdir::WalkDir::new(path)
        .follow_root_links(false)
        .into_iter()
        .enumerate()
    {
        if walked as u64 >= MAX_WALK_ENTRIES_PER_BUCKET {
            truncated = true;
            break;
        }
        match entry {
            Ok(entry) if entry.file_type().is_symlink() => {}
            Ok(entry) => match entry.metadata() {
                Ok(metadata) if metadata.is_file() => visit(entry.path(), &metadata),
                Ok(_) => {}
                Err(_) => truncated = true,
            },
            Err(_) => truncated = true,
        }
    }
    truncated
}

fn dir_size_shared(path: &Path, seen: &mut HashSet<FileIdentity>) -> DirSizeSample {
    measure_directory(path, seen, |_, _, _| {})
}

fn measure_directory(
    path: &Path,
    seen: &mut HashSet<FileIdentity>,
    mut record: impl FnMut(&FileIdentity, u64, u64),
) -> DirSizeSample {
    let mut bytes = 0u64;
    let mut incomplete = false;
    let truncated = walk_bucket_files(path, |path, metadata| {
        let Ok((identity, links)) = file_identity_and_links(path, metadata) else {
            incomplete = true;
            return;
        };
        if seen.len() as u64 >= MAX_WALK_ENTRIES_PER_BUCKET && !seen.contains(&identity) {
            incomplete = true;
            return;
        }
        record(&identity, metadata.len(), links);
        if seen.insert(identity) {
            bytes = bytes.saturating_add(metadata.len());
        }
    });
    DirSizeSample {
        bytes,
        truncated: truncated || incomplete,
    }
}

const RETIRED_DB: &str = "snapshot.db";

const RETIRED_CHECKOUT_GRACE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

fn db_sidecar(suffix: &str) -> bool {
    matches!(
        suffix,
        "" | "-wal" | "-shm" | "-journal" | ".invalid" | ".corrupt"
    )
}

fn store_file(name: &str, db: &str) -> bool {
    name.strip_prefix(db).is_some_and(db_sidecar)
        || db.strip_suffix(".db").is_some_and(|stem| {
            stem.starts_with("snapshot-v") && name.strip_suffix(".reuse-fence") == Some(stem)
        })
}

fn database_name(name: &str) -> Option<&str> {
    let (db, suffix) = name.split_at(name.find(".db")? + ".db".len());
    db_sidecar(suffix).then_some(db)
}

fn newer_checkout_file(name: &str) -> bool {
    is_newer_reuse_fence(name)
        || database_name(name)
            .and_then(snapshot_db_generation)
            .is_some_and(|generation| generation > STORE_GENERATION)
}

fn checkout_database(name: &str) -> Option<&str> {
    let db = database_name(name)?;
    (db == RETIRED_DB
        || db == SNAPSHOT_DB_FILE
        || snapshot_db_generation(db).is_some_and(|generation| generation < STORE_GENERATION))
    .then_some(db)
}

fn owned_checkout_file(name: &str) -> bool {
    checkout_database(name).is_some()
        || name.strip_suffix(".reuse-fence").is_some_and(|stem| {
            let db = format!("{stem}.db");
            checkout_database(&db).is_some()
        })
}

fn sidecar_database(name: &str) -> Option<String> {
    if let Some(stem) = name.strip_suffix(".reuse-fence") {
        Some(format!("{stem}.db"))
    } else {
        database_name(name).map(str::to_owned)
    }
}

fn database_missing(dir: &Path, db: &str) -> bool {
    dir.join(db)
        .symlink_metadata()
        .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
}

fn checkout_last_use(dir: &Path, db: &str) -> io::Result<SystemTime> {
    let last_use = |metadata: fs::Metadata| {
        let modified = metadata.modified()?;
        Ok::<_, io::Error>(
            metadata
                .accessed()
                .map_or(modified, |time| time.max(modified)),
        )
    };
    if !dir.join(db).try_exists()? {
        // With no database, age the surviving files by their last write.
        return StoreFiles::read(dir, &[db])?
            .0
            .values()
            .map(|(_, modified, _, _)| *modified)
            .max()
            .ok_or_else(|| io::Error::other("index last use is unavailable"));
    }
    let mut latest = None;
    for suffix in ["", "-wal", "-journal"] {
        match dir.join(format!("{db}{suffix}")).symlink_metadata() {
            Ok(file) => latest = latest.max(Some(last_use(file)?)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    latest.ok_or_else(|| io::Error::other("index last use is unavailable"))
}

fn retired_checkout_expired(dir: &Path, db: &str) -> bool {
    // Automatic cleanup keeps the grace period and leaves stores with
    // unknown read activity for an explicit clean.
    let known_access = || -> io::Result<bool> {
        let metadata = dir.join(db).symlink_metadata()?;
        Ok(metadata.accessed()? > metadata.modified()?)
    };
    known_access().unwrap_or(false)
        && checkout_last_use(dir, db)
            .and_then(|time| time.elapsed().map_err(io::Error::other))
            .is_ok_and(|age| age >= RETIRED_CHECKOUT_GRACE)
}

#[derive(Default)]
struct StoreFiles(BTreeMap<String, (FileIdentity, SystemTime, u64, u64)>);

impl StoreFiles {
    // Only direct children are owned. A nested snapshot.db may be a payload.
    fn read(dir: &Path, databases: &[&str]) -> io::Result<Self> {
        Self::read_matching(dir, |name| databases.iter().any(|db| store_file(name, db)))
    }
    fn read_matching(dir: &Path, owns: impl Fn(&str) -> bool) -> io::Result<Self> {
        check_directory(dir)?;
        let mut files = Self::default();
        for (i, entry) in fs::read_dir(dir)?.enumerate() {
            if i as u64 >= MAX_WALK_ENTRIES_PER_BUCKET {
                return Err(io::Error::other("incomplete store inventory"));
            }
            let path = entry?.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !owns(name) {
                continue;
            }
            let m = path.symlink_metadata()?;
            if !m.is_file() {
                return Err(io::Error::other("not a regular store file"));
            }
            let (identity, links) = file_identity_and_links(&path, &m)?;
            files
                .0
                .insert(name.to_owned(), (identity, m.modified()?, m.len(), links));
        }
        Ok(files)
    }
    fn checkout(dir: &Path) -> io::Result<Self> {
        Self::read_matching(dir, |name| {
            owned_checkout_file(name)
                || (newer_checkout_file(name)
                    && sidecar_database(name)
                        .is_some_and(|db| db != name && database_missing(dir, &db)))
        })
    }
    fn retired_versioned(&self) -> BTreeSet<String> {
        self.0
            .keys()
            .filter_map(|name| {
                let db = sidecar_database(name)?;
                (db != RETIRED_DB && db != SNAPSHOT_DB_FILE).then_some(db)
            })
            .collect()
    }
    fn unchanged_checkout(&self, dir: &Path) -> io::Result<()> {
        if Self::checkout(dir)?.durable().eq(self.durable()) {
            Ok(())
        } else {
            Err(changed())
        }
    }
    fn has(&self, db: &str) -> bool {
        self.0.keys().any(|n| store_file(n, db))
    }
    fn bytes(&self, db: &str) -> u64 {
        let mut files = RemovalFiles::default();
        for (name, (id, _, size, links)) in &self.0 {
            if store_file(name, db) {
                files.record(id.to_owned(), *size, *links);
            }
        }
        files.reclaimable().bytes
    }
    // Reading a store makes SQLite rewrite its shared-memory index and may add
    // an empty WAL. Neither carries a change, and our own measurement does it too.
    fn durable(&self) -> impl Iterator<Item = (&String, &(FileIdentity, SystemTime, u64, u64))> {
        self.0.iter().filter(|(name, (_, _, size, _))| {
            !name.ends_with("-shm") && !(name.ends_with("-wal") && *size == 0)
        })
    }
    fn unchanged(&self, dir: &Path, databases: &[&str]) -> io::Result<()> {
        if Self::read(dir, databases)?.durable().eq(self.durable()) {
            Ok(())
        } else {
            Err(changed())
        }
    }
    fn modified(&self, db: &str) -> SystemTime {
        self.durable()
            .filter(|(name, _)| name.strip_prefix(db).is_some_and(db_sidecar))
            .map(|(_, v)| v.1)
            .max()
            .unwrap_or(SystemTime::UNIX_EPOCH)
    }
    fn remove(dir: &Path, db: &str) -> io::Result<()> {
        // SQLite may have added or dropped a shared-memory index meanwhile.
        let files = Self::read(dir, &[db])?;
        let marker = format!("{db}.invalid");
        let has_db = files.0.contains_key(db);
        // Keep readers out even if journal or database removal fails.
        if has_db && db != ANALYSES_DB_FILE && !files.0.contains_key(&marker) {
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(dir.join(&marker))?;
        }
        for name in files
            .0
            .keys()
            .filter(|name| name.as_str() != db && *name != &marker)
        {
            fs::remove_file(dir.join(name))?;
        }
        if has_db {
            fs::remove_file(dir.join(db))?;
        }
        if files.0.contains_key(&marker) || (has_db && db != ANALYSES_DB_FILE) {
            fs::remove_file(dir.join(marker))?;
        }
        match fs::remove_dir(dir) {
            Err(err) if err.kind() == io::ErrorKind::DirectoryNotEmpty => Ok(()),
            result => result,
        }
    }
}

fn check_directory(dir: &Path) -> io::Result<()> {
    if dir.parent().is_some_and(Path::is_symlink) || !dir.symlink_metadata()?.is_dir() {
        return Err(io::Error::other("unsafe cache directory"));
    }
    Ok(())
}

fn check_lock_path(path: &Path) -> io::Result<()> {
    if path.parent().is_some_and(Path::is_symlink) || path.is_symlink() {
        return Err(io::Error::other("unsafe cache lock path"));
    }
    if path.try_exists()? {
        let meta = path.symlink_metadata()?;
        if !meta.is_file() || file_identity_and_links(path, &meta)?.1 > 1 {
            return Err(io::Error::other("unsafe cache lock file"));
        }
    }
    Ok(())
}

// Preview probes existing locks only. A forced pass creates the same lock
// files as writers, including the unversioned pair used before schema 15.
fn clean_lock(path: &Path, force: bool) -> io::Result<Option<SnapshotCacheLock>> {
    check_lock_path(path)?;
    if !force {
        if path.try_exists()? && !crate::snapshot::store::lock_is_free(&fs::File::open(path)?)? {
            return Err(io::Error::other("cache lock is in use"));
        }
        return Ok(None);
    }
    try_clean_lock(path).map(Some).map_err(io::Error::other)
}

fn checkout_lease(dir: &Path, retired: bool, force: bool) -> io::Result<Option<CheckoutLease>> {
    let path = dir.with_extension(if retired { "lease" } else { "v15.lease" });
    check_lock_path(&path)?;
    if !force && !path.try_exists()? {
        return Ok(None);
    }
    if force && !retired {
        return crate::snapshot_db::try_checkout_retirement(dir).map(Some);
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .write(force)
        .create(force)
        .truncate(false)
        .open(path)?;
    CheckoutLease::try_exclusive(file)?
        .map(Some)
        .ok_or_else(|| io::Error::other("active SQLite readers"))
}

fn changed() -> io::Error {
    io::Error::other("entry changed since measurement")
}

impl MeasuredBucketEntry {
    fn clean(&self, base: &Path, db: &str, force: bool) -> io::Result<u64> {
        self.clean_if(base, db, force, || true)
    }

    fn clean_if(
        &self,
        base: &Path,
        db: &str,
        force: bool,
        eligible: impl FnOnce() -> bool,
    ) -> io::Result<u64> {
        check_directory(&self.path)?;
        if !crate::snapshot::is_valid_global_cache_bucket_id(&self.id) {
            return Err(io::Error::other("invalid bucket id"));
        }
        let _activity = if db != RETIRED_DB {
            clean_lock(
                &crate::snapshot::checkout_activity_path(base, &self.id),
                force,
            )?
        } else {
            None
        };
        let locks = base.join("locks");
        let _lock = clean_lock(&locks.join(format!("{}.v15.lock", self.id)), force)?;
        let _old_lock = if db == RETIRED_DB || self.kind == PruneBucketKind::Project {
            clean_lock(&locks.join(format!("{}.lock", self.id)), force)?
        } else {
            None
        };
        ensure_inactive_bucket(&self.path)?;
        if self.kind == PruneBucketKind::Project {
            check_directory(&self.path)?;
            if project_revision(&self.path)? != self.mtime {
                return Err(changed());
            }
            if force {
                remove_view(&self.path)?;
            }
            return Ok(self.reclaimable_bytes);
        }
        let _lease = checkout_lease(&self.path, db == RETIRED_DB, force)?;
        self.files.unchanged_checkout(&self.path)?;
        if snapshot_db_generation(db).is_some_and(|generation| generation > STORE_GENERATION)
            && !database_missing(&self.path, db)
        {
            return Err(changed());
        }
        if !eligible() {
            return Err(changed());
        }
        if force {
            StoreFiles::remove(&self.path, db)?;
        }
        Ok(self.files.bytes(db))
    }
}

fn fresh_blob_refs(base: &Path, generation: &str) -> io::Result<BlobKeySet> {
    let mut live = HashSet::new();
    for entry in enumerate_store_sub_entries(base, CHECKOUTS_DIR)
        .map_err(|_| io::Error::other("incomplete checkout inventory"))?
    {
        let dir = entry.path();
        let files = StoreFiles::checkout(&dir)?;
        if files
            .retired_versioned()
            .iter()
            .any(|db| files.0.contains_key(db))
        {
            return Err(io::Error::other(
                "retired checkout may still reference shared analysis",
            ));
        }
        for db in [SNAPSHOT_DB_FILE, RETIRED_DB] {
            let path = dir.join(db);
            if !path.try_exists()? {
                continue;
            }
            let (gen_id, refs) = store_refs(&path)?;
            if gen_id == generation {
                live.extend(refs);
            }
        }
    }
    Ok(live)
}

impl MeasuredBlobStore {
    fn clean(&self, base: &Path, force: bool) -> io::Result<(usize, u64)> {
        let lock_path = crate::snapshot::blobs_generation_lock_path_in(base, &self.gen_id);
        check_lock_path(&lock_path)?;
        if !force {
            clean_lock(&lock_path, false)?;
            return Ok((self.orphan_rows, self.reclaimable_bytes));
        }
        let _guard = crate::snapshot::try_acquire_blobs_gc_lock_in(base, &self.gen_id)
            .map_err(io::Error::other)?;
        self.files.unchanged(&self.path, &[ANALYSES_DB_FILE])?;
        // A checkout may have been published or skipped since the preview.
        // Re-enumerate even when the plan expected no surviving checkouts.
        let refs = fresh_blob_refs(base, &self.gen_id)?;
        let index = &self.index;
        let (live, orphans, _) = index.estimate_gc(&refs, self.total_bytes);
        if live == 0 {
            StoreFiles::remove(&self.path, ANALYSES_DB_FILE)?;
            return Ok((orphans, self.total_bytes));
        }
        if orphans == 0 {
            return Err(changed());
        }
        let result = gc_orphan_rows(&self.path.join(ANALYSES_DB_FILE), &refs)?;
        Ok((result.removed_rows, result.bytes_freed))
    }
}

fn ensure_inactive_bucket(path: &Path) -> std::io::Result<()> {
    if crate::snapshot::store::bucket_is_active(path)? {
        Err(std::io::Error::other(format!(
            "snapshot generation in {} is held by active work",
            path.display()
        )))
    } else {
        Ok(())
    }
}

fn sweep_removed_objects(base: &Path) -> std::io::Result<u64> {
    if base.join("objects").is_symlink() || base.join("projects").is_symlink() {
        return Err(io::Error::other("unsafe shared object directory"));
    }
    crate::snapshot::store::sweep_orphan_objects(base)
}

/// One 0.16 SQLite store directory under the cache base
/// (`checkouts/<checkout_id>` or `blobs/<analysis_generation>`).
struct StoreDir {
    kind: &'static str,
    id: String,
    path: std::path::PathBuf,
}

fn enumerate_store_dirs(base: &Path) -> Vec<StoreDir> {
    let mut dirs = Vec::new();
    for (kind, sub) in [("checkout", CHECKOUTS_DIR), ("blobs", BLOBS_DIR)] {
        // Enumerate this cache namespace's own store directories.
        // nosemgrep: rust.actix.path-traversal.tainted-path.tainted-path
        let Ok(entries) = fs::read_dir(base.join(sub)) else {
            continue;
        };
        for entry in entries.flatten().take(MAX_WALK_ENTRIES_PER_BUCKET as usize) {
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let Some(id) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            dirs.push(StoreDir {
                kind,
                id,
                path: entry.path(),
            });
        }
    }
    dirs.sort_by(|left, right| (left.kind, &left.id).cmp(&(right.kind, &right.id)));
    dirs
}

/// List per-checkout and seed stores (`only_checkout` narrows checkouts to
/// one project; seed stores are shared and always listed).
fn print_store_inventory(base: &Path, only_checkout: Option<&str>) {
    if base.is_relative() {
        return;
    }
    let current = generation_segment();
    let dirs: Vec<StoreDir> = enumerate_store_dirs(base)
        .into_iter()
        .filter(|dir| dir.kind != "checkout" || only_checkout.is_none_or(|id| dir.id == id))
        .collect();
    if dirs.is_empty() {
        return;
    }
    println!();
    println!("SQLite stores: {}", base.display());
    for dir in &dirs {
        let note = if dir.kind == "blobs"
            && analysis_generation_number(&dir.id)
                .is_some_and(|generation| generation > STORE_GENERATION)
        {
            " (newer analysis generation; retained)"
        } else if dir.kind == "blobs" && dir.id != current {
            " (stale analysis generation; removed by `loct cache clean --force`)"
        } else {
            ""
        };
        println!(
            "  {} {} | {}{}",
            dir.kind,
            dir.id,
            format_size_sample(dir_size(&dir.path)),
            note
        );
    }
}

fn size_in_mb(bytes: u64) -> f64 {
    bytes as f64 / 1_000_000.0
}

fn format_size(bytes: u64) -> String {
    if bytes < 1_000 {
        format!("{}B", bytes)
    } else if bytes < 1_000_000 {
        format!("{:.1}KB", bytes as f64 / 1_000.0)
    } else if bytes < 1_000_000_000 {
        format!("{:.1}MB", size_in_mb(bytes))
    } else {
        format!("{:.2}GB", bytes as f64 / 1_000_000_000.0)
    }
}

fn format_size_sample(sample: DirSizeSample) -> String {
    format!(
        "{}{}",
        if sample.truncated { "≥" } else { "" },
        format_size(sample.bytes)
    )
}

// A checkout, its views and retained objects can share hardlinks. Only the
// last unlink frees bytes. Preview and successful retirement use the same tally.
#[derive(Default)]
struct RemovalFiles {
    links: HashMap<FileIdentity, (u64, u64, u64)>,
    truncated: bool,
}

impl RemovalFiles {
    fn measure(&mut self, root: &Path, checkout_only: bool) {
        let mut incomplete = false;
        let truncated = walk_bucket_files(root, |path, metadata| {
            if !checkout_only
                || (path.parent() == Some(root)
                    && path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(owned_checkout_file))
            {
                match file_identity_and_links(path, metadata) {
                    Ok((identity, links)) => self.record(identity, metadata.len(), links),
                    Err(_) => incomplete = true,
                }
            }
        });
        self.truncated |= truncated || incomplete;
    }

    fn record(&mut self, identity: FileIdentity, bytes: u64, links: u64) {
        let record = self.links.entry(identity).or_insert((bytes, links, 0));
        record.2 = record.2.saturating_add(1);
    }

    fn reclaimable(self) -> DirSizeSample {
        let mut bytes = 0u64;
        for (size, links, removed) in self.links.into_values() {
            if removed >= links {
                bytes = bytes.saturating_add(size);
            }
        }
        DirSizeSample {
            bytes,
            truncated: self.truncated,
        }
    }
}

fn remove_view(path: &Path) -> io::Result<()> {
    let meta = path.symlink_metadata()?;
    if meta.is_dir() {
        ensure_inactive_bucket(path)?;
        fs::remove_dir_all(path)
    } else if meta.is_file() {
        fs::remove_file(path)
    } else {
        Err(changed())
    }
}

/// Parse "7d" or "30d" into seconds.
use crate::config::{
    parse_cache_age as parse_duration_days, parse_cache_size as parse_size_budget,
};

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn versioned_retirement_requires_known_idle_time_and_a_free_checkout() {
        let base = TempDir::new().unwrap();
        let base = base.path();
        let id = "0123456789abcdef";
        let dir = base.join(CHECKOUTS_DIR).join(id);
        fs::create_dir_all(&dir).unwrap();
        let current = dir.join(SNAPSHOT_DB_FILE);
        let old = dir.join("snapshot-v15.db");
        let retired_fence = dir.join("snapshot-v15.reuse-fence");
        let future = dir.join(format!("snapshot-v{}.db", STORE_GENERATION + 1));
        for file in [&current, &old, &retired_fence, &future] {
            fs::write(file, "index").unwrap();
        }

        let now = SystemTime::now();
        let modified = now - RETIRED_CHECKOUT_GRACE * 2;
        let set_access = |accessed| {
            fs::File::open(&old)
                .unwrap()
                .set_times(
                    fs::FileTimes::new()
                        .set_modified(modified)
                        .set_accessed(accessed),
                )
                .unwrap();
        };
        set_access(modified);
        prune_retired_checkouts(base);
        assert!(old.is_file(), "unknown last use");
        set_access(now);
        prune_retired_checkouts(base);
        assert!(old.is_file(), "recently used");

        set_access(modified + Duration::from_secs(60));
        let reader = fs::File::create(dir.with_extension("v15.lease")).unwrap();
        fs4::fs_std::FileExt::lock_shared(&reader).unwrap();
        prune_retired_checkouts(base);
        assert!(old.is_file(), "lease held by an older reader");
        drop(reader);
        prune_retired_checkouts(base);
        assert!(!old.exists(), "idle retired index");
        assert!(!retired_fence.exists(), "retired reuse fence");
        assert!(current.is_file());
        assert!(future.is_file());
    }

    #[test]
    fn forced_size_clean_removes_versioned_retired_indexes_before_current() {
        let base = TempDir::new().unwrap();
        let base = base.path();
        let dir = base.join(CHECKOUTS_DIR).join("0123456789abcdef");
        fs::create_dir_all(&dir).unwrap();
        let current = dir.join(SNAPSHOT_DB_FILE);
        let old = dir.join("snapshot-v15.db");
        let future = dir.join(format!("snapshot-v{}.db", STORE_GENERATION + 1));
        fs::write(&current, [1; 16]).unwrap();
        fs::write(&old, [2; 64]).unwrap();
        fs::write(&future, [3; 16]).unwrap();

        // Without retirement, 96 bytes would be charged against the cache.
        assert_exit(handle_prune_filtered(base, None, Some(32), true), 0);
        assert!(!old.exists());
        assert_eq!(fs::read(current).unwrap(), [1; 16]);
        assert_eq!(fs::read(future).unwrap(), [3; 16]);
    }

    #[test]
    fn test_format_size() {
        assert_eq!(format_size(0), "0B");
        assert_eq!(format_size(512), "512B");
        assert_eq!(format_size(1_000), "1.0KB");
        assert_eq!(format_size(1_500), "1.5KB");
        assert_eq!(format_size(1_000_000), "1.0MB");
        assert_eq!(format_size(1_000_000_000), "1.00GB");
        assert_eq!(
            format_size_sample(DirSizeSample {
                bytes: 1_000_000,
                truncated: true,
            }),
            "≥1.0MB"
        );
    }

    #[test]
    fn test_parse_duration_days() {
        assert_eq!(parse_duration_days("7d"), Some(7 * 86400));
        assert_eq!(parse_duration_days("30d"), Some(30 * 86400));
        assert_eq!(parse_duration_days("1d"), Some(86400));
        assert_eq!(parse_duration_days("30"), Some(30 * 86400));
        assert_eq!(parse_duration_days("abc"), None);
        assert_eq!(parse_duration_days(&u64::MAX.to_string()), None);
    }

    #[test]
    fn parse_size_budget_supports_human_units() {
        assert_eq!(parse_size_budget("1GB"), Some(1_000_000_000));
        assert_eq!(parse_size_budget("500MB"), Some(500_000_000));
        assert_eq!(parse_size_budget("250M"), Some(250_000_000));
        assert_eq!(parse_size_budget("1500KB"), Some(1_500_000));
        assert_eq!(parse_size_budget("2G"), Some(2_000_000_000));
        assert_eq!(parse_size_budget("123456"), Some(123_456));
        assert_eq!(parse_size_budget("1.5GB"), Some(1_500_000_000));
        // case + whitespace tolerant
        assert_eq!(parse_size_budget(" 1 gb "), Some(1_000_000_000));
        // garbage rejected
        assert_eq!(parse_size_budget("abc"), None);
        assert_eq!(parse_size_budget(""), None);
        assert_eq!(parse_size_budget("-1GB"), None);
    }

    #[test]
    fn cache_bucket_enumeration_errors_are_rejected_for_cleanup() {
        let iterator_error = std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "fixture bucket cannot be enumerated",
        );
        let enumeration =
            collect_cache_bucket_entries([Err::<std::fs::DirEntry, _>(iterator_error)]);

        assert!(
            matches!(enumeration.into_complete(), Err(1)),
            "cleanup must reject an incomplete top-level bucket inventory"
        );

        let temp = TempDir::new().expect("create cache root");
        let bucket = temp.path().join("removed-after-read-dir");
        fs::create_dir(&bucket).expect("create bucket");
        let entry = fs::read_dir(temp.path())
            .expect("read cache root")
            .next()
            .expect("bucket entry")
            .expect("read bucket entry");
        fs::remove_dir(&bucket).expect("remove bucket before metadata read");

        let enumeration = collect_cache_bucket_entries([Ok(entry)]);
        assert_eq!(enumeration.errors, 1);
        assert!(enumeration.entries.is_empty());
    }

    #[test]
    fn cache_bucket_inventory_stops_before_visiting_after_budget_expiry() {
        let temp = TempDir::new().expect("create cache root");
        fs::create_dir(temp.path().join("unvisited-bucket")).expect("create bucket");
        let budget = EnumerationBudget::start(std::time::Duration::ZERO);
        let mut visited = 0;

        let summary = visit_cache_bucket_entries(
            fs::read_dir(temp.path()).expect("read cache root"),
            Some(&budget),
            |_| visited += 1,
        );

        assert!(summary.time_ceiling_hit);
        assert_eq!(visited, 0, "expired inventories must not retain a bucket");
    }

    #[test]
    fn cache_bucket_rows_stay_bounded_and_keep_the_largest_entries() {
        let mut rows = Vec::new();
        for size_bytes in [1, 4, 3, 2] {
            retain_cache_bucket_row(
                &mut rows,
                CacheBucketRow {
                    org_repo: format!("org/repo-{size_bytes}"),
                    project_path: format!("/repo-{size_bytes}"),
                    size_bytes,
                    truncated: false,
                    meta: String::new(),
                },
                2,
            );
        }
        rows.sort_by(cache_bucket_row_order);

        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows.iter().map(|row| row.size_bytes).collect::<Vec<_>>(),
            vec![4, 3]
        );
    }

    #[test]
    #[cfg(unix)]
    fn hardlinked_payloads_count_once_against_the_real_prune_budget() {
        let temp = TempDir::new().expect("cache fixture");
        let base = temp.path();
        let newest = base.join("projects/newest");
        let older = base.join("projects/older");
        fs::create_dir_all(&newest).expect("newest bucket");
        fs::create_dir_all(&older).expect("older bucket");
        let payload = older.join("snapshot.json");
        fs::write(&payload, [1_u8; 128]).expect("shared payload");
        fs::hard_link(&payload, newest.join("snapshot.json")).expect("alias in newest");
        fs::hard_link(&payload, older.join("latest.json")).expect("second alias in older");
        for path in [&payload, &older] {
            fs::File::open(path)
                .expect("open fixture entry")
                .set_modified(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(60))
                .expect("age the older bucket");
        }
        fs::write(newest.join("private"), [2_u8; 256]).expect("newest-only bytes");
        assert_eq!(measure_remaining_cache(base), Some(384));

        assert!(matches!(
            handle_prune_filtered(base, None, Some(128), true),
            DispatchResult::Exit(0)
        ));
        assert!(!newest.exists(), "oversized newest bucket must go");
        assert!(
            older.exists(),
            "shared bytes are now charged to this bucket"
        );
        assert_eq!(measure_remaining_cache(base), Some(128));

        assert!(matches!(
            handle_prune_filtered(base, None, Some(127), true),
            DispatchResult::Exit(0)
        ));
        assert!(!older.exists(), "the remaining aliases exceed this budget");
        assert_eq!(measure_remaining_cache(base), Some(0));
    }

    #[test]
    #[serial_test::serial]
    fn loaded_snapshot_pins_the_checkout_until_its_last_clone_drops() {
        let (cache, _guard) = crate::snapshot::test_env::isolated_cache();
        let project = TempDir::new().unwrap();
        let root = project.path();
        Snapshot::new(vec![root.display().to_string()])
            .save(root)
            .unwrap();

        let loaded = Snapshot::load(root).unwrap();
        let resident = loaded.clone();
        let db = checkout_dir(root).join(SNAPSHOT_DB_FILE);
        let projects = cache.path().join("projects");

        assert_exit(handle_clean(true, None, None, None, true), 1);
        assert!(db.is_file());
        drop(loaded);
        assert_exit(handle_clean_project(root, &projects, false, true), 2);
        assert!(db.is_file());
        drop(resident);
        assert_exit(handle_clean_project(root, &projects, false, true), 0);
        assert!(!db.exists());
    }

    #[test]
    #[serial_test::serial]
    fn read_only_snapshot_keeps_an_index_without_an_activity_lock() {
        let (cache, _guard) = crate::snapshot::test_env::isolated_cache();
        let project = TempDir::new().unwrap();
        let root = project.path();
        Snapshot::new(vec![root.display().to_string()])
            .save(root)
            .unwrap();

        let activity = crate::snapshot::checkout_activity_path(
            cache.path(),
            &crate::snapshot::project_cache_id(root),
        );
        assert!(!activity.exists());
        let snapshot = Snapshot::load_with_options(root, true, true).unwrap();
        assert!(
            !activity.exists(),
            "read-only loads do not create an activity file"
        );
        let index = checkout_dir(root).join(SNAPSHOT_DB_FILE);
        assert_exit(handle_clean(true, None, None, None, true), 1);
        assert!(index.exists());
        drop(snapshot);
        assert_exit(handle_clean(true, None, None, None, true), 0);
        assert!(!index.exists());
    }

    #[test]
    #[serial_test::serial]
    fn sqlite_readers_prevent_global_and_project_retirement() {
        let (cache, _guard) = crate::snapshot::test_env::isolated_cache();
        let project = TempDir::new().unwrap();
        let root = project.path();
        Snapshot::new(vec![root.display().to_string()])
            .save(root)
            .unwrap();
        let open = || {
            crate::snapshot_db::CheckoutStore::open_read_only(root)
                .unwrap()
                .unwrap()
        };
        let reader = open();
        let second = open();
        let db = reader.db_path().to_owned();
        let sidecars: Vec<_> = [
            crate::snapshot_db::SNAPSHOT_DB_WAL,
            crate::snapshot_db::SNAPSHOT_DB_SHM,
        ]
        .map(|name| db.with_file_name(name))
        .into_iter()
        .filter(|path| path.exists())
        .collect();
        let projects = cache.path().join("projects");
        assert!(matches!(
            handle_clean(true, None, None, None, true),
            DispatchResult::Exit(1)
        ));
        assert!(reader.generation().is_ok());
        drop(second);
        assert!(matches!(
            handle_clean_project(root, &projects, false, true),
            DispatchResult::Exit(2)
        ));
        assert!(db.is_file());
        assert!(sidecars.iter().all(|path| path.is_file()));
        drop(reader);
        assert!(matches!(
            handle_clean_project(root, &projects, false, true),
            DispatchResult::Exit(0)
        ));
        assert!(!db.exists());
        Snapshot::new(vec![root.display().to_string()])
            .save(root)
            .unwrap();
        assert!(matches!(
            handle_clean(true, None, None, None, true),
            DispatchResult::Exit(0)
        ));
        assert!(!db.exists());
    }

    #[test]
    #[serial_test::serial]
    fn clean_preserves_active_snapshot_then_retires_orphan_after_release() {
        let _legacy_json = crate::snapshot::test_env::legacy_json_publication();
        let (cache, _guard) = crate::snapshot::test_env::isolated_cache();
        let project = TempDir::new().expect("project");
        let root = project.path().canonicalize().expect("root");
        let snapshot = Snapshot::new(vec![root.display().to_string()]);
        snapshot.save(&root).expect("publish snapshot");
        let bucket = project_cache_dir(&root);
        let projects = cache.path().join("projects");
        assert!(matches!(
            handle_clean_project(&root, &projects, false, true),
            DispatchResult::Exit(2)
        ));
        assert!(bucket.exists(), "active snapshot view must remain");
        drop(snapshot);
        assert!(matches!(
            handle_clean_project(&root, &projects, false, true),
            DispatchResult::Exit(0)
        ));
        assert!(!bucket.exists());
        assert!(
            !fs::read_dir(cache.path().join("objects"))
                .expect("objects")
                .any(|entry| entry.expect("entry").path().is_dir()),
            "released orphan payload must be retired"
        );
    }

    #[test]
    #[serial_test::serial]
    fn clean_preview_does_not_create_locks_or_retire_objects() {
        let (cache, _guard) = crate::snapshot::test_env::isolated_cache();
        let project = TempDir::new().expect("project");
        let root = project.path().canonicalize().expect("root");
        let snapshot = Snapshot::new(vec![root.display().to_string()]);
        snapshot.save(&root).expect("publish snapshot");
        drop(snapshot);
        let lock_dir = cache.path().join("locks");
        if lock_dir.exists() {
            fs::remove_dir_all(&lock_dir).expect("remove owned fixture lock files");
        }
        let before = walkdir::WalkDir::new(cache.path())
            .into_iter()
            .map(|entry| {
                let entry = entry.expect("entry");
                (
                    entry.path().to_path_buf(),
                    entry.metadata().expect("metadata").len(),
                )
            })
            .collect::<BTreeSet<_>>();
        assert!(matches!(
            handle_clean(true, None, None, None, false),
            DispatchResult::Exit(1)
        ));
        let after = walkdir::WalkDir::new(cache.path())
            .into_iter()
            .map(|entry| {
                let entry = entry.expect("entry");
                (
                    entry.path().to_path_buf(),
                    entry.metadata().expect("metadata").len(),
                )
            })
            .collect::<BTreeSet<_>>();
        assert_eq!(
            after, before,
            "preview must leave cache paths and payload bytes unchanged"
        );
        assert!(!lock_dir.exists(), "preview must not create lock files");
    }

    #[test]
    #[serial_test::serial]
    fn external_cache_clean_preserves_active_generation_and_authored_config() {
        let _legacy_json = crate::snapshot::test_env::legacy_json_publication();
        let project = TempDir::new().expect("project");
        let root = project.path().canonicalize().expect("root");
        let (cache, _guard) = crate::snapshot::test_env::isolated_cache();
        let namespace = root.join(".loctree");
        fs::create_dir(&namespace).expect("config directory");
        let config = "[cache]\nauto_clean=false\nmax_size='1GB'\n";
        fs::write(namespace.join("config.toml"), config).expect("authored config");
        fs::write(namespace.join("suppressions.toml"), "# user suppressions\n")
            .expect("suppressions");
        fs::write(namespace.join("loctree-fail.md"), "# retained feedback\n").expect("feedback");
        fs::write(namespace.join("notes.json"), "{\"authored\":true}").expect("authored notes");
        let snapshot = Snapshot::new(vec![root.display().to_string()]);
        snapshot.save(&root).expect("publish snapshot");
        assert!(matches!(
            handle_clean_project(&root, &cache.path().join("projects"), false, true),
            DispatchResult::Exit(2)
        ));
        assert!(Snapshot::snapshot_path(&root).exists());
        drop(snapshot);
        assert!(matches!(
            handle_clean_project(&root, &cache.path().join("projects"), false, true),
            DispatchResult::Exit(0)
        ));
        assert!(!Snapshot::snapshot_path(&root).exists());
        assert_eq!(
            fs::read_to_string(namespace.join("config.toml")).expect("retained config"),
            config
        );
        assert_eq!(
            fs::read_to_string(namespace.join("suppressions.toml")).expect("retained suppressions"),
            "# user suppressions\n"
        );
        assert_eq!(
            fs::read_to_string(namespace.join("loctree-fail.md")).expect("retained feedback"),
            "# retained feedback\n"
        );
        assert!(namespace.join("notes.json").exists());
        assert!(
            !fs::read_dir(cache.path().join("objects"))
                .expect("objects")
                .any(|entry| entry.expect("entry").path().is_dir()),
            "released payload must be swept in its own namespace"
        );
    }

    #[test]
    #[serial_test::serial]
    fn external_cache_clean_keeps_unreferenced_active_baseline_object() {
        let _legacy_json = crate::snapshot::test_env::legacy_json_publication();
        let project = TempDir::new().expect("project");
        let root = project.path().canonicalize().expect("root");
        let (cache, _guard) = crate::snapshot::test_env::isolated_cache();
        let namespace = root.join(".loctree");
        fs::create_dir(&namespace).expect("config directory");
        fs::write(namespace.join("config.toml"), "[cache]\nauto_clean=false\n").expect("config");
        let mut baseline = Snapshot::new(vec![root.display().to_string()]);
        baseline
            .files
            .push(crate::types::FileAnalysis::new("baseline.ts".into()));
        baseline.save(&root).expect("baseline");
        let mut current = Snapshot::new(vec![root.display().to_string()]);
        current
            .files
            .push(crate::types::FileAnalysis::new("current.ts".into()));
        current.save(&root).expect("current");
        drop(current);
        assert!(matches!(
            handle_clean_project(&root, &cache.path().join("projects"), false, true),
            DispatchResult::Exit(0)
        ));
        let objects = fs::read_dir(cache.path().join("objects"))
            .expect("objects")
            .filter_map(Result::ok)
            .filter(|entry| entry.path().is_dir())
            .count();
        assert_eq!(
            objects, 1,
            "an active baseline survives after its old view was replaced"
        );
        drop(baseline);
        assert!(matches!(
            handle_clean(true, None, None, None, true),
            DispatchResult::Exit(0)
        ));
        assert!(
            !fs::read_dir(cache.path().join("objects"))
                .expect("objects")
                .any(|entry| entry.expect("entry").path().is_dir())
        );
        assert!(namespace.join("config.toml").exists());
    }

    #[test]
    #[serial_test::serial]
    fn try_lock_global_cache_buckets_is_deterministic_and_contended() {
        let (cache_dir, _guard) = crate::snapshot::test_env::isolated_cache();
        let projects = cache_dir.path().join("projects");
        let bucket_a = projects.join("aaaaaaaaaaaaaaaa");
        let bucket_b = projects.join("bbbbbbbbbbbbbbbb");
        fs::create_dir_all(&bucket_a).expect("create bucket a");
        fs::create_dir_all(&bucket_b).expect("create bucket b");
        fs::write(bucket_a.join("payload"), [1_u8; 32]).expect("write a");
        fs::write(bucket_b.join("payload"), [2_u8; 32]).expect("write b");

        let entries: Vec<_> = fs::read_dir(&projects)
            .expect("read projects")
            .map(|entry| entry.expect("dir entry"))
            .collect();
        assert_eq!(entries.len(), 2);

        let locks = try_lock_global_cache_buckets(&entries).expect("lock all free buckets");
        assert_eq!(locks.len(), 2);

        // Second acquisition of the same set must fail closed (contended) while
        // the first guards are still held.
        let contended = try_lock_global_cache_buckets(&entries).expect_err("must contend");
        assert!(matches!(contended.1, SnapshotCacheLockError::Contended));
        drop(locks);

        // After release, locks are acquirable again.
        let _reacquired = try_lock_global_cache_buckets(&entries).expect("reacquire after release");
    }

    #[test]
    #[serial_test::serial]
    fn handle_clean_max_size_skips_only_the_locked_bucket() {
        let (cache_dir, _guard) = crate::snapshot::test_env::isolated_cache();
        let projects = cache_dir.path().join("projects");
        let bucket_a = projects.join("aaaaaaaaaaaaaaaa");
        let bucket_b = projects.join("bbbbbbbbbbbbbbbb");
        fs::create_dir_all(&bucket_a).expect("create bucket a");
        fs::create_dir_all(&bucket_b).expect("create bucket b");
        fs::write(bucket_a.join("payload"), [1_u8; 64]).expect("write a");
        fs::write(bucket_b.join("payload"), [2_u8; 64]).expect("write b");

        // Simulate Snapshot::save holding the per-bucket exclusive lock.
        let _writer = try_acquire_snapshot_cache_lock_for_bucket_id("aaaaaaaaaaaaaaaa")
            .expect("writer acquires bucket lock");

        // The locked bucket alone exceeds this limit, but b can still be freed.
        assert_exit(handle_clean(false, None, None, Some("1B"), true), 1);
        assert!(bucket_a.exists(), "contended bucket must survive");
        assert!(!bucket_b.exists(), "unrelated bucket should be cleaned");

        fs::create_dir(&bucket_b).expect("recreate bucket b");
        fs::write(bucket_b.join("payload"), [2_u8; 64]).expect("write b");
        assert_exit(handle_clean(false, None, None, Some("100B"), true), 1);
        assert!(bucket_a.exists(), "contended bucket must survive");
        assert!(!bucket_b.exists(), "unrelated bucket should be cleaned");
    }

    #[test]
    fn test_select_project_path_prefers_shortest_root() {
        let now = SystemTime::UNIX_EPOCH;
        let primary = CacheSnapshotRecord {
            metadata: SnapshotMetadata {
                schema_version: "0.9.0".to_string(),
                generated_at: "2026-03-31T16:18:00Z".to_string(),
                roots: vec!["/tmp/demo".to_string()],
                git_owner_repo: Some("vetcoders/demo".to_string()),
                git_repo: Some("demo".to_string()),
                git_branch: Some("main".to_string()),
                git_commit: Some("abc123".to_string()),
                ..SnapshotMetadata::default()
            },
            modified_at: now,
            is_latest_pointer: false,
        };
        let nested = CacheSnapshotRecord {
            metadata: SnapshotMetadata {
                schema_version: "0.9.0".to_string(),
                generated_at: "2026-03-31T16:19:00Z".to_string(),
                roots: vec!["/tmp/demo/src".to_string()],
                git_owner_repo: Some("vetcoders/demo".to_string()),
                git_repo: Some("demo".to_string()),
                git_branch: Some("feature".to_string()),
                git_commit: Some("def456".to_string()),
                ..SnapshotMetadata::default()
            },
            modified_at: now,
            is_latest_pointer: false,
        };

        let snapshots = vec![&primary, &nested];
        assert_eq!(
            select_project_path(&snapshots),
            Some("/tmp/demo".to_string())
        );
    }

    #[test]
    fn test_resolve_org_repo_label_uses_local_fallback_for_non_git_bucket() {
        let snapshot = CacheSnapshotRecord {
            metadata: SnapshotMetadata {
                schema_version: "0.9.0".to_string(),
                generated_at: "2026-03-31T16:18:00Z".to_string(),
                roots: vec!["/tmp/local-project".to_string()],
                ..SnapshotMetadata::default()
            },
            modified_at: SystemTime::UNIX_EPOCH,
            is_latest_pointer: false,
        };
        let snapshots = vec![&snapshot];

        assert_eq!(
            resolve_org_repo_label(&snapshots, "abc123deadbeef00", "/tmp/local-project"),
            "local/local-project"
        );
    }

    #[test]
    fn test_format_cache_meta_skips_latest_pointer_duplicates() {
        let older = CacheSnapshotRecord {
            metadata: SnapshotMetadata {
                schema_version: "0.9.0".to_string(),
                generated_at: "2026-03-30T12:00:00Z".to_string(),
                roots: vec!["/tmp/demo".to_string()],
                git_owner_repo: Some("vetcoders/demo".to_string()),
                git_repo: Some("demo".to_string()),
                git_branch: Some("main".to_string()),
                git_commit: Some("aaa111".to_string()),
                ..SnapshotMetadata::default()
            },
            modified_at: SystemTime::UNIX_EPOCH,
            is_latest_pointer: false,
        };
        let newer = CacheSnapshotRecord {
            metadata: SnapshotMetadata {
                schema_version: "0.9.0".to_string(),
                generated_at: "2026-03-31T12:00:00Z".to_string(),
                roots: vec!["/tmp/demo".to_string()],
                git_owner_repo: Some("vetcoders/demo".to_string()),
                git_repo: Some("demo".to_string()),
                git_branch: Some("feature".to_string()),
                git_commit: Some("bbb222".to_string()),
                ..SnapshotMetadata::default()
            },
            modified_at: SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(10),
            is_latest_pointer: false,
        };
        let latest_pointer = CacheSnapshotRecord {
            metadata: SnapshotMetadata {
                schema_version: "0.9.0".to_string(),
                generated_at: "2026-03-31T12:00:00Z".to_string(),
                roots: vec!["/tmp/demo".to_string()],
                git_owner_repo: Some("vetcoders/demo".to_string()),
                git_repo: Some("demo".to_string()),
                git_branch: Some("feature".to_string()),
                git_commit: Some("bbb222".to_string()),
                ..SnapshotMetadata::default()
            },
            modified_at: SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(20),
            is_latest_pointer: true,
        };

        let snapshots = [older, newer, latest_pointer];
        let effective = effective_bucket_snapshots(&snapshots);
        assert_eq!(
            format_cache_meta(&effective),
            "scans 2; branches 2; latest 2026-03-31T12:00:00Z; ref feature@bbb222; schema 0.9.0"
        );
    }

    #[test]
    fn test_collect_cache_bucket_row_falls_back_without_snapshot_metadata() {
        let temp = TempDir::new().expect("create temp bucket");
        fs::write(temp.path().join("artifact.bin"), b"cache-bytes").expect("write artifact");

        let row = collect_cache_bucket_row("feedfacecafebeef", temp.path(), None);

        assert_eq!(row.org_repo, "unknown/feedfacecafebeef");
        assert_eq!(row.project_path, "(unknown path)");
        assert_eq!(row.meta, "scans 0; latest unknown; schema unknown");
        assert!(row.size_bytes > 0);
        assert!(!row.truncated);
    }

    /// Audit class H: an exhausted time budget must surface as `truncated`,
    /// never as a polished exact size.
    #[test]
    fn collect_cache_bucket_row_marks_truncated_on_expired_budget() {
        let temp = TempDir::new().expect("create temp bucket");
        fs::write(temp.path().join("artifact.bin"), b"cache-bytes").expect("write artifact");

        let expired = EnumerationBudget::start(std::time::Duration::ZERO);
        let row = collect_cache_bucket_row("feedfacecafebeef", temp.path(), Some(&expired));

        assert!(row.truncated, "expired budget must mark the row truncated");
    }

    #[test]
    fn collect_cache_bucket_row_marks_walk_errors_incomplete() {
        let temp = TempDir::new().expect("create cache root");
        let missing = temp.path().join("missing-bucket");

        let row = collect_cache_bucket_row("feedfacecafebeef", &missing, None);

        assert!(
            row.truncated,
            "walk errors must mark the row as a lower bound"
        );
        assert_eq!(row.size_bytes, 0);
    }

    #[test]
    fn collect_cache_bucket_stats_marks_metadata_errors_incomplete() {
        let temp = TempDir::new().expect("create cache root");
        let path = temp.path().join("removed-after-walk");
        fs::write(&path, b"cache-bytes").expect("write cache file");
        let entry = walkdir::WalkDir::new(&path)
            .into_iter()
            .next()
            .expect("root entry")
            .expect("walk cache file");
        fs::remove_file(&path).expect("remove file before metadata read");

        let stats = collect_cache_bucket_stats_entries([Ok(entry)], temp.path(), None);

        assert!(
            stats.truncated,
            "metadata errors must mark cache-list statistics incomplete"
        );
        assert_eq!(stats.size_bytes, 0);
    }

    fn assert_exit(result: DispatchResult, expected: i32) {
        match result {
            DispatchResult::Exit(code) => assert_eq!(code, expected, "expected exit {expected}"),
            DispatchResult::ShowHelp
            | DispatchResult::ShowLegacyHelp
            | DispatchResult::ShowFullHelp
            | DispatchResult::ShowVersion
            | DispatchResult::Continue(_) => {
                panic!("expected exit {expected}, got non-exit dispatch result")
            }
        }
    }

    /// Handler belt-and-suspenders: an empty path must not resolve to cwd
    /// even if a caller bypasses the parser.
    #[test]
    #[serial_test::serial]
    fn cache_clean_empty_path_handler_refuses_without_deleting() {
        let (_cache_dir, _guard) = crate::snapshot::test_env::isolated_cache();
        let known_project = TempDir::new().expect("known project");
        let known_bucket = project_cache_dir(known_project.path());
        fs::create_dir_all(&known_bucket).expect("create known bucket");
        fs::write(known_bucket.join("payload"), b"keep-me").expect("write payload");

        assert_exit(
            handle_clean(false, Some(Path::new("")), None, None, true),
            2,
        );
        assert!(
            known_bucket.exists(),
            "empty --project must not delete any bucket"
        );
    }

    #[test]
    #[serial_test::serial]
    fn cache_clean_unknown_project_refused_with_known_buckets() {
        let (_cache_dir, _guard) = crate::snapshot::test_env::isolated_cache();
        let known_project = TempDir::new().expect("known project");
        let known_bucket = project_cache_dir(known_project.path());
        fs::create_dir_all(&known_bucket).expect("create known bucket");
        fs::write(known_bucket.join("payload"), b"keep-me").expect("write payload");
        let bucket_id = known_bucket
            .file_name()
            .expect("bucket id")
            .to_string_lossy()
            .into_owned();

        let missing = TempDir::new().expect("unknown project");
        let projects_dir = crate::snapshot::cache_base_dir().join("projects");
        let known = known_cache_bucket_ids(&projects_dir);
        assert!(
            known.contains(&bucket_id),
            "fixture bucket {bucket_id} must appear in known ids: {known:?}"
        );
        let msg = format_unknown_project_refusal(missing.path(), &known);
        assert!(
            msg.contains("Refusing cache clean"),
            "unknown project must refuse, got: {msg}"
        );
        assert!(
            msg.contains("Known cache buckets"),
            "refusal must list known buckets, got: {msg}"
        );
        assert!(
            msg.contains(&bucket_id),
            "refusal must name the live bucket {bucket_id}, got: {msg}"
        );
        assert!(
            msg.contains("No cache entries were removed"),
            "refusal must attest zero deletions, got: {msg}"
        );

        assert_exit(
            handle_clean(false, Some(missing.path()), None, None, true),
            2,
        );
        assert!(
            known_bucket.exists(),
            "unknown project --force must not delete known buckets"
        );
    }

    #[test]
    #[serial_test::serial]
    fn cache_clean_project_without_force_is_preview_only() {
        let (_cache_dir, _guard) = crate::snapshot::test_env::isolated_cache();
        let project = TempDir::new().expect("project");
        let bucket = project_cache_dir(project.path());
        fs::create_dir_all(&bucket).expect("create bucket");
        fs::write(bucket.join("payload"), b"preview-me").expect("write payload");

        assert_exit(
            handle_clean(false, Some(project.path()), None, None, false),
            1,
        );
        assert!(
            bucket.exists(),
            "preview without --force must not delete the addressed bucket"
        );
    }

    /// `--project` trims that checkout's `task-*` atlas runs (or removes them
    /// all with `--all`) and leaves `project` / `scope-*` plus the flat mirror.
    /// A global clean does not walk `.loctree` trees.
    #[test]
    #[serial_test::serial]
    fn cache_clean_project_trims_task_atlases_and_spares_other_checkouts() {
        let (_cache_dir, _guard) = crate::snapshot::test_env::isolated_cache();

        fn seed(project: &std::path::Path) {
            let atlas = atlas_dir_for_project(project);
            fs::create_dir_all(&atlas).expect("atlas root");
            let runs = atlas.join(CONTEXT_ATLAS_RUNS_DIR);
            fs::write(atlas.join("00-core-map.md"), b"FLAT_MIRROR_KEEP").expect("flat card");
            let rows = [
                ("project", "project", "2026-06-01T00:00:00.000000Z"),
                ("scope-kept", "scope", "2026-06-02T00:00:00.000000Z"),
                (
                    "legacy-kept",
                    "legacy_unknown_scope",
                    "2026-06-03T00:00:00.000000Z",
                ),
                ("task-0001", "task", "2026-07-01T00:00:01.000000Z"),
                ("task-0002", "task", "2026-07-01T00:00:02.000000Z"),
                ("task-0003", "task", "2026-07-01T00:00:03.000000Z"),
                ("task-0004", "task", "2026-07-01T00:00:04.000000Z"),
                ("task-0005", "task", "2026-07-01T00:00:05.000000Z"),
            ];
            let mut refs = Vec::new();
            for (id, kind, generated_at) in rows {
                let dir = runs.join(id);
                fs::create_dir_all(&dir).expect("run dir");
                fs::write(dir.join("marker.txt"), id.as_bytes()).expect("marker");
                refs.push(serde_json::json!({
                    "identity": { "atlas_id": id, "kind": kind },
                    "snapshot": "test@abc",
                    "generated_at": generated_at,
                    "atlas_dir": dir.display().to_string(),
                    "manifest": dir.join("manifest.md").display().to_string(),
                    "manifest_json": dir.join("manifest.json").display().to_string(),
                }));
            }
            let manifest_json = atlas.join("manifest.json");
            let manifest_md = atlas.join("manifest.md");
            let body = serde_json::json!({
                "protocol": "loctree.context_atlas.v1",
                "analysis_generation": crate::snapshot::ANALYSIS_GENERATION,
                "program_version": crate::BUILD_VERSION,
                "status": "atlas_ready",
                "project": project.display().to_string(),
                "snapshot": "test@abc",
                "generated_at": "2026-07-01T00:00:05.000000Z",
                "atlas_dir": atlas.display().to_string(),
                "manifest": manifest_md.display().to_string(),
                "manifest_json": manifest_json.display().to_string(),
                "recommended_start": atlas.join("00-core-map.md").display().to_string(),
                "identity": { "atlas_id": "project", "kind": "project" },
                "atlases": refs,
                "cards": [],
                "message": "test",
            });
            fs::write(
                &manifest_json,
                serde_json::to_string_pretty(&body).expect("manifest json"),
            )
            .expect("write manifest");
        }

        fn task_names(project: &std::path::Path) -> Vec<String> {
            let runs = atlas_dir_for_project(project).join(CONTEXT_ATLAS_RUNS_DIR);
            let mut names: Vec<String> = fs::read_dir(&runs)
                .expect("runs")
                .map(|entry| {
                    entry
                        .expect("entry")
                        .file_name()
                        .to_string_lossy()
                        .into_owned()
                })
                .filter(|name| name.starts_with("task-"))
                .collect();
            names.sort();
            names
        }

        let project = TempDir::new().expect("project");
        let other = TempDir::new().expect("other checkout");
        seed(project.path());
        seed(other.path());
        let bucket = project_cache_dir(project.path());
        fs::create_dir_all(&bucket).expect("bucket");
        fs::write(bucket.join("payload"), b"cache").expect("payload");

        assert_exit(handle_clean(true, None, None, None, true), 0);
        assert!(!bucket.exists(), "global --all removes snapshot buckets");
        assert_eq!(
            task_names(project.path()),
            vec![
                "task-0001".to_string(),
                "task-0002".to_string(),
                "task-0003".to_string(),
                "task-0004".to_string(),
                "task-0005".to_string(),
            ],
            "global --all keeps current cached atlas runs"
        );
        assert_eq!(task_names(other.path()).len(), 5);

        fs::create_dir_all(&bucket).expect("recreate bucket");
        fs::write(bucket.join("payload"), b"cache").expect("payload");
        assert_exit(
            handle_clean(false, Some(project.path()), None, None, true),
            0,
        );
        assert!(
            !bucket.exists(),
            "project clean still removes the snapshot bucket"
        );
        assert_eq!(
            task_names(project.path()),
            vec![
                "task-0003".to_string(),
                "task-0004".to_string(),
                "task-0005".to_string(),
            ]
        );
        let runs = atlas_dir_for_project(project.path()).join(CONTEXT_ATLAS_RUNS_DIR);
        assert!(runs.join("project").is_dir());
        assert!(runs.join("scope-kept").is_dir());
        assert!(runs.join("legacy-kept").is_dir());
        assert_eq!(
            fs::read_to_string(atlas_dir_for_project(project.path()).join("00-core-map.md"))
                .expect("flat card"),
            "FLAT_MIRROR_KEEP"
        );
        let catalog: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(atlas_dir_for_project(project.path()).join("manifest.json"))
                .expect("catalog"),
        )
        .expect("catalog json");
        for atlas in catalog["atlases"].as_array().expect("atlases") {
            let id = atlas["identity"]["atlas_id"].as_str().expect("atlas id");
            assert!(
                runs.join(id).is_dir(),
                "catalog must not name removed run {id}"
            );
        }
        assert_eq!(
            task_names(other.path()).len(),
            5,
            "other checkout stays intact"
        );

        let wiped = TempDir::new().expect("all-flag project");
        seed(wiped.path());
        let wiped_bucket = project_cache_dir(wiped.path());
        fs::create_dir_all(&wiped_bucket).expect("wiped bucket");
        fs::write(wiped_bucket.join("payload"), b"cache").expect("payload");
        assert_exit(handle_clean(true, Some(wiped.path()), None, None, true), 0);
        assert!(
            task_names(wiped.path()).is_empty(),
            "--all removes every task run"
        );
        let wiped_runs = atlas_dir_for_project(wiped.path()).join(CONTEXT_ATLAS_RUNS_DIR);
        assert!(wiped_runs.join("project").is_dir());
        assert!(wiped_runs.join("scope-kept").is_dir());
        assert!(wiped_runs.join("legacy-kept").is_dir());
        assert_eq!(
            fs::read_to_string(atlas_dir_for_project(wiped.path()).join("00-core-map.md"))
                .expect("flat card"),
            "FLAT_MIRROR_KEEP"
        );
    }

    #[test]
    #[serial_test::serial]
    fn clean_all_removes_only_outdated_generated_atlas_files() {
        let (_cache_dir, _guard) = crate::snapshot::test_env::isolated_cache();
        let project = TempDir::new().expect("project");
        let atlas = atlas_dir_for_project(project.path());
        let run = atlas.join(CONTEXT_ATLAS_RUNS_DIR).join("project");
        for dir in [&atlas, &run] {
            fs::create_dir_all(dir).expect("atlas directory");
            fs::write(
                dir.join("manifest.json"),
                br#"{"protocol":"loctree.context_atlas.v1","analysis_generation":"loctree-structural-v1-older","program_version":"0.1.0"}"#,
            )
            .expect("outdated manifest");
            fs::write(dir.join("03-intent-map.md"), "Cached card").expect("card");
        }
        let note = atlas.join("maintainer-notes.md");
        fs::write(&note, "Project note").expect("unrelated note");

        assert_exit(handle_clean(true, None, None, None, false), 1);
        assert!(run.join("03-intent-map.md").is_file());
        assert_exit(handle_clean(true, None, None, None, true), 0);
        for dir in [&atlas, &run] {
            assert!(!dir.join("manifest.json").exists());
            assert!(!dir.join("03-intent-map.md").exists());
        }
        assert_eq!(
            fs::read_to_string(note).expect("note retained"),
            "Project note"
        );
    }
}
