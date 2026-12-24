//! Handler for `loct cache` commands (list, stats, clean, prune).

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::cli::command::{CacheAction, CacheOptions};
use crate::snapshot::{
    Snapshot, SnapshotCacheLock, SnapshotCacheLockError, SnapshotMetadata, cache_base_dir,
    project_cache_dir, reclaim_dead_lock_metadata, try_acquire_snapshot_cache_lock,
    try_acquire_snapshot_cache_lock_for_bucket_id,
};
use crate::snapshot_db::blobs::{
    ANALYSES_DB_FILE, BLOBS_DIR, BlobEntriesIndex, gc_orphan_rows, generation_segment,
    load_blob_entries_readonly,
};
use crate::snapshot_db::{
    CHECKOUTS_DIR, CheckoutStore, SNAPSHOT_DB_FILE, StoreInspection, checkout_dir,
    read_blob_refs_readonly_at,
};
use time::{OffsetDateTime, format_description::well_known::Iso8601};

use super::super::DispatchResult;
use super::context::atlas::{
    CONTEXT_ATLAS_RUNS_DIR, TASK_ATLAS_KEEP_LAST, atlas_dir_for_project, prune_project_task_atlases,
};
use super::resource_limits::{
    CACHE_ENUM_TIME_CEILING, DirSizeSample, EnumerationBudget, MAX_LIST_ROWS,
    MAX_SNAPSHOT_METADATA_PARSE_BYTES, MAX_WALK_ENTRIES_PER_BUCKET, SnapshotMetadataRead,
    read_snapshot_metadata_bounded,
};

pub fn handle_cache_command(opts: &CacheOptions) -> DispatchResult {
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

    if max_age_secs.is_none() && size_budget.is_none() {
        // Unconditional `--all` clean (parser guarantees `all == true` here).
        return handle_clean_all(&base, force);
    }

    // Filtered prune (`--older-than` and/or `--max-size`, with or without `--all`).
    handle_prune_filtered(&base, max_age_secs, size_budget, force)
}

fn enumerate_store_sub_entries(
    base: &Path,
    sub: &str,
) -> Result<Vec<std::fs::DirEntry>, (String, usize)> {
    let dir = base.join(sub);
    if !dir.exists() {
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
    enumeration.into_complete().map_err(|errors| {
        eprintln!(
            "Cannot safely enumerate cache buckets: encountered {} filesystem/metadata error(s). No cache entries were removed.",
            errors
        );
        (sub.to_string(), errors)
    })
}

fn try_lock_bucket_ids(
    ids: &BTreeSet<String>,
) -> Result<Vec<SnapshotCacheLock>, (String, SnapshotCacheLockError)> {
    let mut locks = Vec::with_capacity(ids.len());
    for bucket_id in ids {
        match try_acquire_snapshot_cache_lock_for_bucket_id(bucket_id) {
            Ok(lock) => locks.push(lock),
            Err(err) => return Err((bucket_id.clone(), err)),
        }
    }
    Ok(locks)
}

fn handle_clean_all(base: &Path, force: bool) -> DispatchResult {
    let Ok(project_entries) = enumerate_store_sub_entries(base, "projects") else {
        return DispatchResult::Exit(2);
    };
    let Ok(checkout_entries) = enumerate_store_sub_entries(base, CHECKOUTS_DIR) else {
        return DispatchResult::Exit(2);
    };
    let Ok(blob_entries) = enumerate_store_sub_entries(base, BLOBS_DIR) else {
        return DispatchResult::Exit(2);
    };

    if project_entries.is_empty() && checkout_entries.is_empty() && blob_entries.is_empty() {
        if force {
            return clean_orphans_only(base, true);
        }
        println!("Nothing to clean.");
        return DispatchResult::Exit(0);
    }

    let mut all_ids = BTreeSet::new();
    for entry in project_entries.iter().chain(checkout_entries.iter()) {
        all_ids.insert(entry.file_name().to_string_lossy().into_owned());
    }

    let _bucket_locks = match if force {
        try_lock_bucket_ids(&all_ids)
    } else {
        Ok(Vec::new())
    } {
        Ok(locks) => locks,
        Err((bucket_id, err)) => {
            eprintln!(
                "Cannot safely clean cache: failed to lock bucket '{}': {}. No cache entries were removed.",
                bucket_id, err
            );
            return DispatchResult::Exit(2);
        }
    };

    let mut to_remove_projects: Vec<(PathBuf, DirSizeSample)> = Vec::new();
    let mut seen = HashSet::new();
    for entry in &project_entries {
        let path = entry.path();
        to_remove_projects.push((path.clone(), dir_size_shared(&path, &mut seen)));
    }
    for (path, _) in &to_remove_projects {
        if let Err(err) = ensure_inactive_bucket(path) {
            eprintln!("Cannot safely clean cache: {err}. No cache entries were removed.");
            return DispatchResult::Exit(2);
        }
    }
    for entry in &checkout_entries {
        let path = entry.path();
        if let Err(err) = ensure_inactive_bucket(&path) {
            eprintln!("Cannot safely clean cache: {err}. No cache entries were removed.");
            return DispatchResult::Exit(2);
        }
    }

    let projects_total = summarize_sizes(&to_remove_projects);
    let mut checkouts_reclaim = DirSizeSample {
        bytes: 0,
        truncated: false,
    };
    let mut preserved_atlas_bytes: u64 = 0;
    for entry in &checkout_entries {
        let path = entry.path();
        let total = dir_size(&path);
        let atlas_bytes = preserved_atlas_size(&path);
        checkouts_reclaim.bytes = checkouts_reclaim
            .bytes
            .saturating_add(total.bytes.saturating_sub(atlas_bytes));
        checkouts_reclaim.truncated |= total.truncated;
        preserved_atlas_bytes = preserved_atlas_bytes.saturating_add(atlas_bytes);
    }
    let mut blobs_total = DirSizeSample {
        bytes: 0,
        truncated: false,
    };
    for entry in &blob_entries {
        let s = dir_size(&entry.path());
        blobs_total.bytes = blobs_total.bytes.saturating_add(s.bytes);
        blobs_total.truncated |= s.truncated;
    }

    if !force {
        let grand_reclaim = projects_total
            .bytes
            .saturating_add(checkouts_reclaim.bytes)
            .saturating_add(blobs_total.bytes);
        eprintln!(
            "Will remove {} project(s) ({}), {} checkout(s) ({}), {} blob store(s) ({}) — total reclaimable {}.",
            to_remove_projects.len(),
            format_size_sample(projects_total),
            checkout_entries.len(),
            format_size_sample(checkouts_reclaim),
            blob_entries.len(),
            format_size_sample(blobs_total),
            format_size(grand_reclaim),
        );
        if preserved_atlas_bytes > 0 {
            eprintln!(
                "  note: {} of context-atlas data under checkouts/ will be preserved.",
                format_size(preserved_atlas_bytes)
            );
        }
        eprintln!("Use --force to skip this confirmation.");
        return DispatchResult::Exit(1);
    }

    let mut summary = remove_candidates(&to_remove_projects);
    let held_ids: HashSet<String> = all_ids.into_iter().collect();
    let stores = sweep_sqlite_stores(base, true, &held_ids);
    summary.freed.bytes = summary.freed.bytes.saturating_add(stores.bytes);
    report_store_sweep(&stores);
    let mut sweep_failed = stores.failed > 0;
    if summary.removed > 0 || !checkout_entries.is_empty() || !blob_entries.is_empty() {
        match sweep_removed_objects(base) {
            Ok(bytes) => summary.freed.bytes = summary.freed.bytes.saturating_add(bytes),
            Err(err) => {
                eprintln!("Shared snapshot cleanup failed after removing views: {err}");
                sweep_failed = true;
            }
        }
    }

    println!(
        "Cleaned {} project(s), {} checkout/blob store(s), freed {}.",
        summary.removed,
        stores.removed,
        format_size_sample(summary.freed)
    );

    if summary.failed == 0 && !sweep_failed {
        DispatchResult::Exit(0)
    } else {
        if summary.failed > 0 {
            eprintln!("Failed to remove {} project(s).", summary.failed);
        }
        DispatchResult::Exit(1)
    }
}

fn preserved_atlas_size(checkout_dir: &Path) -> u64 {
    let atlas = checkout_dir.join(super::context::atlas::CONTEXT_ATLAS_DIR);
    if atlas.is_dir() {
        dir_size(&atlas).bytes
    } else {
        0
    }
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
    id: String,
    path: PathBuf,
    mtime: SystemTime,
    total_bytes: u64,
    reclaimable_bytes: u64,
}

struct MeasuredBlobStore {
    gen_id: String,
    path: PathBuf,
    mtime: SystemTime,
    total_bytes: u64,
    index: Option<BlobEntriesIndex>,
    // Current GC state:
    remove_whole_dir: bool,
    orphan_rows: usize,
    reclaimable_bytes: u64,
    surviving_bytes: u64,
}

type BlobKeySet = HashSet<(String, String)>;
type CheckoutRefsMap = HashMap<String, (String, BlobKeySet)>;
type LiveRefsByGen = HashMap<String, BlobKeySet>;

impl MeasuredBlobStore {
    fn recompute_for_refs(
        &mut self,
        live_refs_by_gen: &LiveRefsByGen,
        any_surviving_checkouts: bool,
        current_gen: &str,
    ) {
        let gen_refs = live_refs_by_gen.get(&self.gen_id);
        match &self.index {
            Some(index) => {
                let empty = HashSet::new();
                let refs = gen_refs.unwrap_or(&empty);
                let (referenced, orphaned, est_reclaim) = index.estimate_gc(refs, self.total_bytes);
                if referenced == 0 {
                    // Nothing in this blob DB is referenced by any surviving checkout.
                    self.remove_whole_dir = true;
                    self.orphan_rows = index.total_rows();
                    self.reclaimable_bytes = self.total_bytes;
                    self.surviving_bytes = 0;
                } else {
                    self.remove_whole_dir = false;
                    self.orphan_rows = orphaned;
                    self.reclaimable_bytes = est_reclaim.min(self.total_bytes);
                    self.surviving_bytes = self.total_bytes.saturating_sub(self.reclaimable_bytes);
                }
            }
            None => {
                // Non-SQLite or uninitialized blob directory: orphaned unless a surviving
                // checkout targets this generation (or it's current with surviving checkouts).
                let is_referenced = gen_refs.is_some_and(|s| !s.is_empty())
                    || (any_surviving_checkouts && self.gen_id == current_gen);
                if !is_referenced {
                    self.remove_whole_dir = true;
                    self.orphan_rows = 0;
                    self.reclaimable_bytes = self.total_bytes;
                    self.surviving_bytes = 0;
                } else {
                    self.remove_whole_dir = false;
                    self.orphan_rows = 0;
                    self.reclaimable_bytes = 0;
                    self.surviving_bytes = self.total_bytes;
                }
            }
        }
    }
}

fn collect_live_refs_by_gen(
    surviving_checkout_ids: &HashSet<String>,
    checkout_refs: &CheckoutRefsMap,
) -> LiveRefsByGen {
    let mut by_gen: LiveRefsByGen = HashMap::new();
    for id in surviving_checkout_ids {
        if let Some((gen_id, refs)) = checkout_refs.get(id) {
            by_gen
                .entry(gen_id.clone())
                .or_default()
                .extend(refs.iter().cloned());
        }
    }
    by_gen
}

fn handle_prune_filtered(
    base: &Path,
    max_age_secs: Option<u64>,
    size_budget: Option<u64>,
    force: bool,
) -> DispatchResult {
    let Ok(project_entries) = enumerate_store_sub_entries(base, "projects") else {
        return DispatchResult::Exit(2);
    };
    let Ok(checkout_entries) = enumerate_store_sub_entries(base, CHECKOUTS_DIR) else {
        return DispatchResult::Exit(2);
    };
    let Ok(blob_entries) = enumerate_store_sub_entries(base, BLOBS_DIR) else {
        return DispatchResult::Exit(2);
    };

    if project_entries.is_empty() && checkout_entries.is_empty() && blob_entries.is_empty() {
        if force {
            return clean_orphans_only(base, false);
        }
        println!("Nothing to clean.");
        return DispatchResult::Exit(0);
    }

    // Lock every project/checkout bucket deterministically before measuring when `--force` is set.
    let mut lock_ids = BTreeSet::new();
    for entry in project_entries.iter().chain(checkout_entries.iter()) {
        lock_ids.insert(entry.file_name().to_string_lossy().into_owned());
    }
    let _bucket_locks = match if force {
        try_lock_bucket_ids(&lock_ids)
    } else {
        Ok(Vec::new())
    } {
        Ok(locks) => locks,
        Err((bucket_id, err)) => {
            eprintln!(
                "Cannot safely clean cache: failed to lock bucket '{}': {}. No cache entries were removed.",
                bucket_id, err
            );
            return DispatchResult::Exit(2);
        }
    };

    // Measure projects newest-first so shared hardlinked payloads are charged
    // to the newest project bucket that retains them.
    let mut raw_projects: Vec<(String, PathBuf, SystemTime)> =
        Vec::with_capacity(project_entries.len());
    for entry in &project_entries {
        let path = entry.path();
        let Ok(mtime) = entry_effective_mtime(&path, None) else {
            eprintln!(
                "Cannot safely apply --max-size: bucket measurement was incomplete for {}.",
                path.display()
            );
            return DispatchResult::Exit(2);
        };
        let id = entry.file_name().to_string_lossy().into_owned();
        raw_projects.push((id, path, mtime));
    }
    raw_projects.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.1.cmp(&b.1)));

    let mut seen_files = HashSet::new();
    let mut bucket_items: Vec<MeasuredBucketEntry> =
        Vec::with_capacity(raw_projects.len() + checkout_entries.len());
    let mut projects_total_before: u64 = 0;

    for (id, path, mtime) in raw_projects {
        let sample = dir_size_shared(&path, &mut seen_files);
        if sample.truncated && size_budget.is_some() {
            eprintln!(
                "Cannot safely apply --max-size: bucket measurement was incomplete for {} \
                 (entry/time ceiling or filesystem/traversal/metadata error). Narrow the \
                 cleanup with --project or --older-than.",
                path.display()
            );
            return DispatchResult::Exit(2);
        }
        projects_total_before = projects_total_before.saturating_add(sample.bytes);
        bucket_items.push(MeasuredBucketEntry {
            kind: PruneBucketKind::Project,
            id,
            path,
            mtime,
            total_bytes: sample.bytes,
            reclaimable_bytes: sample.bytes,
        });
    }

    let objects_dir = base.join("objects");
    let objects_extra_before = if objects_dir.exists() {
        let s = dir_size_shared(&objects_dir, &mut seen_files);
        if s.truncated && size_budget.is_some() {
            eprintln!(
                "Cannot safely apply --max-size: bucket measurement was incomplete for {}.",
                objects_dir.display()
            );
            return DispatchResult::Exit(2);
        }
        s.bytes
    } else {
        0
    };

    let current_gen = generation_segment();
    let mut checkouts_total_before: u64 = 0;
    let mut checkout_refs: CheckoutRefsMap = HashMap::new();
    let mut surviving_checkout_ids: HashSet<String> = HashSet::new();

    for entry in &checkout_entries {
        let path = entry.path();
        let id = entry.file_name().to_string_lossy().into_owned();
        let Ok(mtime) = entry_effective_mtime(&path, Some(SNAPSHOT_DB_FILE)) else {
            eprintln!(
                "Cannot safely apply --max-size: bucket measurement was incomplete for {}.",
                path.display()
            );
            return DispatchResult::Exit(2);
        };
        let sample = dir_size(&path);
        if sample.truncated && size_budget.is_some() {
            eprintln!(
                "Cannot safely apply --max-size: bucket measurement was incomplete for {} \
                 (entry/time ceiling or filesystem/traversal/metadata error). Narrow the \
                 cleanup with --project or --older-than.",
                path.display()
            );
            return DispatchResult::Exit(2);
        }
        let atlas_bytes = preserved_atlas_size(&path);
        let reclaimable = sample.bytes.saturating_sub(atlas_bytes);
        checkouts_total_before = checkouts_total_before.saturating_add(sample.bytes);

        if let Ok(Some(refs)) = read_blob_refs_readonly_at(&path.join(SNAPSHOT_DB_FILE)) {
            let gen_id = refs
                .analysis_generation
                .unwrap_or_else(|| current_gen.clone());
            checkout_refs.insert(id.clone(), (gen_id, refs.files));
        }
        surviving_checkout_ids.insert(id.clone());

        bucket_items.push(MeasuredBucketEntry {
            kind: PruneBucketKind::Checkout,
            id,
            path,
            mtime,
            total_bytes: sample.bytes,
            reclaimable_bytes: reclaimable,
        });
    }

    let mut blobs_total_before: u64 = 0;
    let mut blob_stores: Vec<MeasuredBlobStore> = Vec::with_capacity(blob_entries.len());
    for entry in &blob_entries {
        let path = entry.path();
        let gen_id = entry.file_name().to_string_lossy().into_owned();
        let Ok(mtime) = entry_effective_mtime(&path, Some(ANALYSES_DB_FILE)) else {
            eprintln!(
                "Cannot safely apply --max-size: bucket measurement was incomplete for {}.",
                path.display()
            );
            return DispatchResult::Exit(2);
        };
        let sample = dir_size(&path);
        if sample.truncated && size_budget.is_some() {
            eprintln!(
                "Cannot safely apply --max-size: bucket measurement was incomplete for {}.",
                path.display()
            );
            return DispatchResult::Exit(2);
        }
        blobs_total_before = blobs_total_before.saturating_add(sample.bytes);
        let index = load_blob_entries_readonly(&path.join(ANALYSES_DB_FILE))
            .ok()
            .flatten();
        blob_stores.push(MeasuredBlobStore {
            gen_id,
            path,
            mtime,
            total_bytes: sample.bytes,
            index,
            remove_whole_dir: false,
            orphan_rows: 0,
            reclaimable_bytes: 0,
            surviving_bytes: sample.bytes,
        });
    }

    let grand_total_before = projects_total_before
        .saturating_add(checkouts_total_before)
        .saturating_add(blobs_total_before)
        .saturating_add(objects_extra_before);

    // Phase 1: GC orphaned blobs (not referenced by any surviving checkout).
    let mut live_refs = collect_live_refs_by_gen(&surviving_checkout_ids, &checkout_refs);
    for blob in &mut blob_stores {
        blob.recompute_for_refs(&live_refs, !surviving_checkout_ids.is_empty(), &current_gen);
    }

    // Phase 2A: Prune entries matching `--older-than`.
    let now = SystemTime::now();
    let mut remove_bucket = vec![false; bucket_items.len()];
    if let Some(max_secs) = max_age_secs {
        for (idx, item) in bucket_items.iter().enumerate() {
            let age_secs = now
                .duration_since(item.mtime)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            if age_secs >= max_secs {
                remove_bucket[idx] = true;
                if item.kind == PruneBucketKind::Checkout {
                    surviving_checkout_ids.remove(&item.id);
                }
            }
        }
        for blob in &mut blob_stores {
            let age_secs = now
                .duration_since(blob.mtime)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            if age_secs >= max_secs {
                blob.remove_whole_dir = true;
                blob.reclaimable_bytes = blob.total_bytes;
                blob.surviving_bytes = 0;
            }
        }
        live_refs = collect_live_refs_by_gen(&surviving_checkout_ids, &checkout_refs);
        for blob in &mut blob_stores {
            if !blob.remove_whole_dir {
                blob.recompute_for_refs(
                    &live_refs,
                    !surviving_checkout_ids.is_empty(),
                    &current_gen,
                );
            }
        }
    }

    let current_surviving_total =
        |removed: &[bool], items: &[MeasuredBucketEntry], blobs: &[MeasuredBlobStore]| -> u64 {
            let buckets_bytes: u64 = items
                .iter()
                .enumerate()
                .map(|(i, item)| {
                    if removed[i] {
                        item.total_bytes.saturating_sub(item.reclaimable_bytes)
                    } else {
                        item.total_bytes
                    }
                })
                .sum();
            let blobs_bytes: u64 = blobs.iter().map(|b| b.surviving_bytes).sum();
            buckets_bytes
                .saturating_add(blobs_bytes)
                .saturating_add(objects_extra_before)
        };

    // Phase 2B: Evict oldest surviving `projects/` and `checkouts/` entries until under `--max-size`,
    // re-GCing newly orphaned blobs after each pruned checkout.
    if let Some(budget) = size_budget {
        let mut order: Vec<usize> = (0..bucket_items.len())
            .filter(|&i| !remove_bucket[i])
            .collect();
        order.sort_by(|&a, &b| {
            bucket_items[a]
                .mtime
                .cmp(&bucket_items[b].mtime)
                .then_with(|| bucket_items[a].path.cmp(&bucket_items[b].path))
        });

        for idx in order {
            if current_surviving_total(&remove_bucket, &bucket_items, &blob_stores) <= budget {
                break;
            }
            remove_bucket[idx] = true;
            if bucket_items[idx].kind == PruneBucketKind::Checkout {
                surviving_checkout_ids.remove(&bucket_items[idx].id);
                live_refs = collect_live_refs_by_gen(&surviving_checkout_ids, &checkout_refs);
                for blob in &mut blob_stores {
                    if !blob.remove_whole_dir {
                        blob.recompute_for_refs(
                            &live_refs,
                            !surviving_checkout_ids.is_empty(),
                            &current_gen,
                        );
                    }
                }
            }
        }

        // Phase 3: If total cache is STILL over `--max-size`, prune oldest remaining blobs safely.
        if current_surviving_total(&remove_bucket, &bucket_items, &blob_stores) > budget {
            let mut blob_order: Vec<usize> = (0..blob_stores.len())
                .filter(|&i| !blob_stores[i].remove_whole_dir && blob_stores[i].surviving_bytes > 0)
                .collect();
            blob_order.sort_by(|&a, &b| {
                blob_stores[a]
                    .mtime
                    .cmp(&blob_stores[b].mtime)
                    .then_with(|| blob_stores[a].path.cmp(&blob_stores[b].path))
            });
            for b_idx in blob_order {
                if current_surviving_total(&remove_bucket, &bucket_items, &blob_stores) <= budget {
                    break;
                }
                blob_stores[b_idx].remove_whole_dir = true;
                blob_stores[b_idx].reclaimable_bytes = blob_stores[b_idx].total_bytes;
                blob_stores[b_idx].surviving_bytes = 0;
            }
        }
    }

    let proj_candidates: Vec<(PathBuf, DirSizeSample)> = bucket_items
        .iter()
        .enumerate()
        .filter(|(i, item)| remove_bucket[*i] && item.kind == PruneBucketKind::Project)
        .map(|(_, item)| {
            (
                item.path.clone(),
                DirSizeSample {
                    bytes: item.reclaimable_bytes,
                    truncated: false,
                },
            )
        })
        .collect();
    let checkout_candidates: Vec<&MeasuredBucketEntry> = bucket_items
        .iter()
        .enumerate()
        .filter(|(i, item)| remove_bucket[*i] && item.kind == PruneBucketKind::Checkout)
        .map(|(_, item)| item)
        .collect();
    let blob_work_count = blob_stores
        .iter()
        .filter(|b| b.remove_whole_dir || b.orphan_rows > 0)
        .count();

    if proj_candidates.is_empty() && checkout_candidates.is_empty() && blob_work_count == 0 {
        if force {
            return clean_orphans_only(base, false);
        }
        println!("Nothing to clean (no entries match criteria).");
        return DispatchResult::Exit(0);
    }

    for (path, _) in &proj_candidates {
        if let Err(err) = ensure_inactive_bucket(path) {
            eprintln!("Cannot safely clean cache: {err}. No cache entries were removed.");
            return DispatchResult::Exit(2);
        }
    }
    for item in &checkout_candidates {
        if let Err(err) = ensure_inactive_bucket(&item.path) {
            eprintln!("Cannot safely clean cache: {err}. No cache entries were removed.");
            return DispatchResult::Exit(2);
        }
    }

    let proj_reclaim_bytes: u64 = proj_candidates.iter().map(|(_, s)| s.bytes).sum();
    let checkout_reclaim_bytes: u64 = checkout_candidates
        .iter()
        .map(|c| c.reclaimable_bytes)
        .sum();
    let checkout_preserved_atlas: u64 = checkout_candidates
        .iter()
        .map(|c| c.total_bytes.saturating_sub(c.reclaimable_bytes))
        .sum();
    let blob_reclaim_bytes: u64 = blob_stores.iter().map(|b| b.reclaimable_bytes).sum();
    let total_reclaim_bytes = proj_reclaim_bytes
        .saturating_add(checkout_reclaim_bytes)
        .saturating_add(blob_reclaim_bytes);
    let estimated_remaining = current_surviving_total(&remove_bucket, &bucket_items, &blob_stores);

    if !force {
        let total_projects = bucket_items
            .iter()
            .filter(|item| item.kind == PruneBucketKind::Project)
            .count();
        let total_checkouts = bucket_items
            .iter()
            .filter(|item| item.kind == PruneBucketKind::Checkout)
            .count();
        let blob_whole_removes = blob_stores.iter().filter(|b| b.remove_whole_dir).count();
        let blob_orphan_rows: usize = blob_stores
            .iter()
            .filter(|b| !b.remove_whole_dir)
            .map(|b| b.orphan_rows)
            .sum();

        eprintln!(
            "Cache total before prune: {} ({} projects, {} checkouts, {} blobs).",
            format_size(grand_total_before),
            format_size(projects_total_before),
            format_size(checkouts_total_before),
            format_size(blobs_total_before),
        );
        eprintln!("Dry-run prune plan:");
        eprintln!(
            "  projects:  remove {} of {} entry/entries (reclaimable {})",
            proj_candidates.len(),
            total_projects,
            format_size(proj_reclaim_bytes),
        );
        eprintln!(
            "  checkouts: remove {} of {} entry/entries (reclaimable {}{})",
            checkout_candidates.len(),
            total_checkouts,
            format_size(checkout_reclaim_bytes),
            if checkout_preserved_atlas > 0 {
                format!(
                    ", preserved context-atlas {}",
                    format_size(checkout_preserved_atlas)
                )
            } else {
                String::new()
            },
        );
        eprintln!(
            "  blobs:     remove {} store(s) + gc {} orphaned seed(s) across {} store(s) (reclaimable ~{})",
            blob_whole_removes,
            blob_orphan_rows,
            blob_stores.len(),
            format_size(blob_reclaim_bytes),
        );
        eprintln!(
            "Total reclaimable: ~{} (estimated remaining: ~{}{})",
            format_size(total_reclaim_bytes),
            format_size(estimated_remaining),
            size_budget
                .map(|b| format!(", budget: {}", format_size(b)))
                .unwrap_or_default(),
        );
        eprintln!("Use --force to skip this confirmation.");
        return DispatchResult::Exit(1);
    }

    // Execute deletions (`--force` is set).
    let mut summary = remove_candidates(&proj_candidates);
    let mut checkouts_removed = 0usize;
    let mut blobs_cleaned = 0usize;
    let mut blobs_rows_removed = 0usize;
    let mut skipped_active: Vec<String> = Vec::new();
    let mut failed = summary.failed;

    for item in checkout_candidates {
        let before = dir_size(&item.path).bytes;
        match retire_checkout_store_preserving_atlas(&item.path) {
            Ok(()) => {
                checkouts_removed += 1;
                let after = if item.path.exists() {
                    dir_size(&item.path).bytes
                } else {
                    0
                };
                summary.freed.bytes = summary
                    .freed
                    .bytes
                    .saturating_add(before.saturating_sub(after));
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                skipped_active.push(item.id.clone());
            }
            Err(err) => {
                failed += 1;
                eprintln!("Failed to retire checkout {}: {}", item.path.display(), err);
            }
        }
    }

    for blob in &blob_stores {
        if !blob.remove_whole_dir && blob.orphan_rows == 0 {
            continue;
        }
        let _guard = match crate::snapshot::try_acquire_blobs_gc_lock_in(base, &blob.gen_id) {
            Ok(lock) => lock,
            Err(SnapshotCacheLockError::Contended) => {
                skipped_active.push(format!("blobs/{}", blob.gen_id));
                continue;
            }
            Err(err) => {
                failed += 1;
                eprintln!("Failed to lock blob store {}: {}", blob.path.display(), err);
                continue;
            }
        };
        if blob.remove_whole_dir {
            match fs::remove_dir_all(&blob.path) {
                Ok(()) => {
                    blobs_cleaned += 1;
                    summary.freed.bytes = summary.freed.bytes.saturating_add(blob.total_bytes);
                }
                Err(err) => {
                    failed += 1;
                    eprintln!(
                        "Failed to remove blob store {}: {}",
                        blob.path.display(),
                        err
                    );
                }
            }
        } else {
            let empty = HashSet::new();
            let refs = live_refs.get(&blob.gen_id).unwrap_or(&empty);
            match gc_orphan_rows(&blob.path.join(ANALYSES_DB_FILE), refs) {
                Ok(outcome) => {
                    if outcome.removed_rows > 0 || outcome.bytes_freed > 0 {
                        blobs_cleaned += 1;
                        blobs_rows_removed += outcome.removed_rows;
                        summary.freed.bytes =
                            summary.freed.bytes.saturating_add(outcome.bytes_freed);
                    }
                }
                Err(err) => {
                    failed += 1;
                    eprintln!(
                        "Failed to GC orphaned seeds in {}: {}",
                        blob.path.display(),
                        err
                    );
                }
            }
        }
    }

    let mut reclaimed_locks = 0usize;
    let locks_dir = base.join("locks");
    if locks_dir.exists()
        && let Ok(entries) = crate::fs_utils::read_dir_within(base, &locks_dir)
    {
        for entry in entries.flatten().take(MAX_WALK_ENTRIES_PER_BUCKET as usize) {
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "lock")
                && reclaim_dead_lock_metadata(&path).unwrap_or(false)
            {
                reclaimed_locks += 1;
            }
        }
    }

    if summary.removed > 0 {
        match sweep_removed_objects(base) {
            Ok(bytes) => summary.freed.bytes = summary.freed.bytes.saturating_add(bytes),
            Err(err) => {
                eprintln!("Shared snapshot cleanup failed after removing views: {err}");
                failed += 1;
            }
        }
    }

    if !skipped_active.is_empty() {
        eprintln!(
            "Kept {} active store(s) held by a live process: {}.",
            skipped_active.len(),
            skipped_active.join(", ")
        );
    }
    if reclaimed_locks > 0 {
        eprintln!(
            "Cleared dead-owner metadata from {} lock file(s).",
            reclaimed_locks
        );
    }

    println!(
        "Cleaned {} project(s), {} checkout(s), {} blob store(s){}, freed {}.",
        summary.removed,
        checkouts_removed,
        blobs_cleaned,
        if blobs_rows_removed > 0 {
            format!(" ({} orphaned seed(s))", blobs_rows_removed)
        } else {
            String::new()
        },
        format_size_sample(summary.freed),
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
            && store_dir
                .join(crate::snapshot_db::SNAPSHOT_DB_FILE)
                .is_file());
    let atlas_runs = atlas_dir_for_project(&proj_path).join(CONTEXT_ATLAS_RUNS_DIR);
    let atlas_runs_exist = atlas_runs.is_dir();
    if !cache_exists && !atlas_runs_exist {
        eprintln!(
            "{}",
            format_unknown_project_refusal(&proj_path, &known_cache_bucket_ids(projects_dir))
        );
        return DispatchResult::Exit(2);
    }
    // Hold the same exclusive lock Snapshot::save/load use so a concurrent
    // writer cannot mutate the bucket between measurement and deletion.
    let _cache_lock = if cache_exists && force {
        match try_acquire_snapshot_cache_lock(&proj_path) {
            Ok(lock) => Some(lock),
            Err(err) => {
                eprintln!(
                    "Cannot safely clean cache for {}: {}. No cache entries were removed.",
                    proj_path.display(),
                    err
                );
                return DispatchResult::Exit(2);
            }
        }
    } else {
        None
    };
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
    if retire_store {
        checkout_files.measure(&store_dir, true);
    }
    let task_keep = if all { 0 } else { TASK_ATLAS_KEEP_LAST };
    if !force {
        if cache_exists {
            let size = if relative_namespace {
                dir_size(&cache_dir)
            } else {
                if cache_dir.exists() {
                    checkout_files.measure(&cache_dir, false);
                }
                checkout_files.reclaimable()
            };
            eprintln!(
                "Will remove cache for {} ({}).",
                proj_path.display(),
                format_size_sample(size)
            );
        }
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
    if cache_exists {
        // Relative overrides are their own namespace, possibly `.loctree`
        // beside authored config. Retire derived views, never the whole
        // namespace (which also owns independently leased object payloads).
        let summary = if relative_namespace {
            match remove_relative_cache_views(&cache_dir, &proj_path) {
                Ok(summary) => summary,
                Err(error) => {
                    eprintln!("Cannot safely enumerate relative cache views: {error}");
                    return DispatchResult::Exit(1);
                }
            }
        } else {
            // The per-checkout SQLite store shares the project lock held
            // above. Retire snapshot files but keep `context-atlas/`, which
            // now lives inside the checkout bucket. Task-run pruning below
            // still applies to that directory.
            let candidates = cache_dir
                .exists()
                .then(|| (cache_dir.clone(), dir_size(&cache_dir)));
            if retire_store {
                if let Err(err) = ensure_inactive_bucket(&store_dir) {
                    eprintln!("Refusing to remove {}: {err}", store_dir.display());
                    return DispatchResult::Exit(1);
                }
                if let Err(err) = retire_checkout_store_preserving_atlas(&store_dir) {
                    if err.kind() == std::io::ErrorKind::WouldBlock {
                        eprintln!("Cannot clean {}: {err}", store_dir.display());
                        return DispatchResult::Exit(2);
                    }
                    eprintln!(
                        "Failed to retire checkout store {}: {err}",
                        store_dir.display()
                    );
                    return DispatchResult::Exit(1);
                }
            }
            remove_candidates_with_files(candidates.as_slice(), checkout_files)
        };
        if summary.failed > 0 {
            return DispatchResult::Exit(1);
        }
        let mut freed = summary.freed;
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
fn remove_relative_cache_views(
    namespace: &Path,
    project: &Path,
) -> std::io::Result<RemovalSummary> {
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
                | "snapshot.reuse-fence"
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
            candidates.push((path.clone(), dir_size(&path)));
        }
    }
    // Enumeration must finish before the first mutation.
    Ok(remove_candidates(&candidates))
}

/// Acquire non-blocking exclusive locks for every global cache bucket, in
/// deterministic path order. On the first failure, previously acquired locks
/// are released automatically when the local `Vec` is dropped.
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

        let identity = file_identity(entry.path(), &metadata);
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

#[cfg(unix)]
type FileIdentity = (u64, u64);
#[cfg(not(unix))]
type FileIdentity = std::path::PathBuf;

#[cfg(unix)]
fn file_identity(_path: &Path, metadata: &fs::Metadata) -> FileIdentity {
    use std::os::unix::fs::MetadataExt;
    (metadata.dev(), metadata.ino())
}

#[cfg(not(unix))]
fn file_identity(path: &Path, _metadata: &fs::Metadata) -> FileIdentity {
    path.to_path_buf()
}

#[cfg(unix)]
fn file_link_count(metadata: &fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    metadata.nlink()
}

#[cfg(not(unix))]
fn file_link_count(_metadata: &fs::Metadata) -> u64 {
    1
}

fn walk_bucket_files(path: &Path, mut visit: impl FnMut(&Path, &fs::Metadata)) -> bool {
    let mut truncated = false;
    for (walked, entry) in walkdir::WalkDir::new(path).into_iter().enumerate() {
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
    let mut bytes = 0u64;
    let mut identity_ceiling = false;
    let truncated = walk_bucket_files(path, |path, metadata| {
        let identity = file_identity(path, metadata);
        if seen.len() as u64 >= MAX_WALK_ENTRIES_PER_BUCKET && !seen.contains(&identity) {
            identity_ceiling = true;
            return;
        }
        if seen.insert(identity) {
            bytes = bytes.saturating_add(metadata.len());
        }
    });
    DirSizeSample {
        bytes,
        truncated: truncated || identity_ceiling,
    }
}

/// Delete a checkout bucket's snapshot store and keep `context-atlas/`.
///
/// The atlas lives inside [`checkout_dir`], so `remove_dir_all` on the
/// bucket would destroy cards before task-run pruning. A checkout with no
/// atlas directory is removed entirely.
fn retire_checkout_store_preserving_atlas(store_dir: &Path) -> std::io::Result<()> {
    let _lease = crate::snapshot_db::try_checkout_retirement(store_dir)?;
    let atlas_name = std::ffi::OsStr::new(super::context::atlas::CONTEXT_ATLAS_DIR);
    if !store_dir.join(atlas_name).is_dir() {
        return fs::remove_dir_all(store_dir);
    }
    // Walk this checkout's own cache bucket; ensure_inactive_bucket ran before retirement.
    // nosemgrep: rust.actix.path-traversal.tainted-path.tainted-path
    for entry in fs::read_dir(store_dir)? {
        let entry = entry?;
        if entry.file_name() == atlas_name {
            continue;
        }
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            fs::remove_dir_all(&path)?;
        } else {
            fs::remove_file(&path)?;
        }
    }
    Ok(())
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
        let note = if dir.kind == "blobs" && dir.id != current {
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

#[derive(Default)]
struct StoreSweep {
    removed: usize,
    bytes: u64,
    failed: usize,
    skipped_active: Vec<String>,
    reclaimed_locks: usize,
}

/// GC the 0.16 SQLite stores.
///
/// - `checkouts/<id>`: only with `include_live` (`--all`), and only under
///   the bucket's project lock; a bucket whose lock another process holds
///   (a running scan, LSP or MCP writer) is skipped and reported. Ids in
///   `held_ids` are already locked by this process.
/// - `blobs/<generation>`: other generations can never seed and are always
///   removed; the current generation only with `include_live`. Every removal
///   takes the generation's lease exclusively; an active seeding pass holds
///   it shared, so its bucket is skipped and reported instead of unlinked.
/// - `locks/*.lock`: dead-PID owner metadata is cleared under a
///   non-blocking exclusive lock; lock files are never unlinked.
fn sweep_sqlite_stores(base: &Path, include_live: bool, held_ids: &HashSet<String>) -> StoreSweep {
    let mut sweep = StoreSweep::default();
    if base.is_relative() {
        return sweep;
    }
    let current = generation_segment();
    for dir in enumerate_store_dirs(base) {
        let removable = match dir.kind {
            "checkout" => include_live,
            _ => include_live || dir.id != current,
        };
        if !removable {
            continue;
        }
        let _guard = if dir.kind == "checkout" && !held_ids.contains(&dir.id) {
            match try_acquire_snapshot_cache_lock_for_bucket_id(&dir.id) {
                Ok(lock) => Some(lock),
                Err(SnapshotCacheLockError::Contended) => {
                    sweep.skipped_active.push(dir.id.clone());
                    continue;
                }
                Err(_) => {
                    sweep.failed += 1;
                    continue;
                }
            }
        } else if dir.kind == "blobs" {
            // Seed writers/readers hold this lease shared; removing a blob
            // bucket without it could unlink the store under an active
            // seeding pass.
            match crate::snapshot::try_acquire_blobs_gc_lock_in(base, &dir.id) {
                Ok(lock) => Some(lock),
                Err(SnapshotCacheLockError::Contended) => {
                    sweep.skipped_active.push(format!("blobs/{}", dir.id));
                    continue;
                }
                Err(_) => {
                    sweep.failed += 1;
                    continue;
                }
            }
        } else {
            None
        };
        let before = dir_size(&dir.path);
        let removed = if dir.kind == "checkout" {
            if let Err(err) = ensure_inactive_bucket(&dir.path) {
                sweep.skipped_active.push(dir.id.clone());
                let _ = err;
                continue;
            }
            retire_checkout_store_preserving_atlas(&dir.path)
        } else {
            fs::remove_dir_all(&dir.path)
        };
        match removed {
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                sweep.skipped_active.push(dir.id.clone());
            }
            Ok(()) => {
                sweep.removed += 1;
                let after = if dir.path.exists() {
                    dir_size(&dir.path).bytes
                } else {
                    0
                };
                sweep.bytes = sweep
                    .bytes
                    .saturating_add(before.bytes.saturating_sub(after));
            }
            Err(_) => sweep.failed += 1,
        }
    }
    // Enumerate this cache namespace's own lock directory.
    // nosemgrep: rust.actix.path-traversal.tainted-path.tainted-path
    if let Ok(entries) = fs::read_dir(base.join("locks")) {
        for entry in entries.flatten().take(MAX_WALK_ENTRIES_PER_BUCKET as usize) {
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "lock")
                && reclaim_dead_lock_metadata(&path).unwrap_or(false)
            {
                sweep.reclaimed_locks += 1;
            }
        }
    }
    sweep
}

fn report_store_sweep(sweep: &StoreSweep) {
    if sweep.removed > 0 {
        println!(
            "Removed {} SQLite store dir(s) ({}).",
            sweep.removed,
            format_size(sweep.bytes)
        );
    }
    if !sweep.skipped_active.is_empty() {
        eprintln!(
            "Kept {} active checkout store(s) held by a live process: {}.",
            sweep.skipped_active.len(),
            sweep.skipped_active.join(", ")
        );
    }
    if sweep.failed > 0 {
        eprintln!("Failed to remove {} SQLite store dir(s).", sweep.failed);
    }
    if sweep.reclaimed_locks > 0 {
        eprintln!(
            "Cleared dead-owner metadata from {} lock file(s).",
            sweep.reclaimed_locks
        );
    }
}

fn clean_orphans_only(base: &Path, all: bool) -> DispatchResult {
    let stores = sweep_sqlite_stores(base, all, &HashSet::new());
    report_store_sweep(&stores);
    if stores.failed > 0 {
        return DispatchResult::Exit(1);
    }
    match sweep_removed_objects(base) {
        Ok(bytes) => {
            let bytes = bytes.saturating_add(stores.bytes);
            if bytes == 0 {
                println!("Nothing to clean (no entries match criteria).");
            } else {
                println!(
                    "No project views to clean; freed {} of unreferenced snapshot payloads.",
                    format_size(bytes)
                );
            }
            DispatchResult::Exit(0)
        }
        Err(error) => {
            eprintln!("Shared snapshot cleanup failed: {error}");
            DispatchResult::Exit(1)
        }
    }
}

fn size_in_mb(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

fn format_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{}B", bytes)
    } else if bytes < 1024 * 1024 {
        format!("{:.1}KB", bytes as f64 / 1024.0)
    } else if bytes < 1024 * 1024 * 1024 {
        format!("{:.1}MB", bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.2}GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    }
}

fn format_size_sample(sample: DirSizeSample) -> String {
    format!(
        "{}{}",
        if sample.truncated { "≥" } else { "" },
        format_size(sample.bytes)
    )
}

fn summarize_sizes(candidates: &[(std::path::PathBuf, DirSizeSample)]) -> DirSizeSample {
    let mut seen = HashSet::new();
    candidates.iter().fold(
        DirSizeSample {
            bytes: 0,
            truncated: false,
        },
        |summary, (path, sample)| {
            let size = dir_size_shared(path, &mut seen);
            DirSizeSample {
                bytes: summary.bytes.saturating_add(size.bytes),
                truncated: summary.truncated || sample.truncated || size.truncated,
            }
        },
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RemovalSummary {
    removed: usize,
    failed: usize,
    freed: DirSizeSample,
}

// A checkout, its views and retained objects can share hardlinks. Only the
// last unlink frees bytes. Preview and successful retirement use the same tally.
#[derive(Default)]
struct RemovalFiles {
    links: HashMap<FileIdentity, (u64, u64, u64)>,
    truncated: bool,
}

impl RemovalFiles {
    fn measure(&mut self, root: &Path, keep_atlas: bool) {
        let atlas = root.join(super::context::atlas::CONTEXT_ATLAS_DIR);
        self.truncated |= walk_bucket_files(root, |path, metadata| {
            if !keep_atlas || !path.starts_with(&atlas) {
                self.record(
                    file_identity(path, metadata),
                    metadata.len(),
                    file_link_count(metadata),
                );
            }
        });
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

fn remove_candidates(candidates: &[(std::path::PathBuf, DirSizeSample)]) -> RemovalSummary {
    remove_candidates_with_files(candidates, RemovalFiles::default())
}

fn remove_candidates_with_files(
    candidates: &[(PathBuf, DirSizeSample)],
    mut removed_files: RemovalFiles,
) -> RemovalSummary {
    let mut summary = RemovalSummary {
        removed: 0,
        failed: 0,
        freed: DirSizeSample {
            bytes: 0,
            truncated: false,
        },
    };

    for (path, size) in candidates {
        if path.is_dir()
            && let Err(err) = ensure_inactive_bucket(path)
        {
            summary.failed += 1;
            eprintln!("Refusing to remove {}: {err}", path.display());
            continue;
        }
        let mut files = Vec::new();
        let truncated = walk_bucket_files(path, |path, metadata| {
            files.push((
                file_identity(path, metadata),
                metadata.len(),
                file_link_count(metadata),
            ));
        });
        let removed = match path.symlink_metadata() {
            Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(path),
            Ok(_) => fs::remove_file(path),
            Err(error) => Err(error),
        };
        if let Err(err) = removed {
            summary.failed += 1;
            eprintln!("Failed to remove {}: {}", path.display(), err);
        } else {
            summary.removed += 1;
            removed_files.truncated |= size.truncated || truncated;
            for (identity, bytes, links) in files {
                removed_files.record(identity, bytes, links);
            }
            if let Some(name) = path.file_name() {
                eprintln!(
                    "  removed {} ({})",
                    name.to_string_lossy(),
                    format_size_sample(*size)
                );
            }
        }
    }

    summary.freed = removed_files.reclaimable();
    summary
}

/// Parse "7d" or "30d" into seconds.
use crate::config::{
    parse_cache_age as parse_duration_days, parse_cache_size as parse_size_budget,
};

/// Given a list of bucket directory entries and a byte budget, return the
/// list of buckets (path, size) that must be evicted to fit. Newest buckets
/// (by mtime) are kept first; remaining buckets are evicted oldest-first.
#[cfg(test)]
fn evict_to_budget(
    entries: &[&std::fs::DirEntry],
    budget_bytes: u64,
) -> Result<Vec<(std::path::PathBuf, DirSizeSample)>, std::path::PathBuf> {
    if entries.is_empty() {
        return Ok(Vec::new());
    }
    let buckets: Result<Vec<(std::path::PathBuf, SystemTime)>, std::path::PathBuf> = entries
        .iter()
        .map(|entry| {
            let path = entry.path();
            let mtime = path
                .metadata()
                .and_then(|metadata| metadata.modified())
                .map_err(|_| path.clone())?;
            Ok((path, mtime))
        })
        .collect();
    let mut buckets = buckets?;
    buckets.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
    let mut seen = HashSet::new();
    let measured = buckets
        .into_iter()
        .map(|(path, mtime)| {
            let size = dir_size_shared(&path, &mut seen);
            (path, mtime, size)
        })
        .collect();
    evict_measured_to_budget(measured, budget_bytes)
}

#[cfg(test)]
fn evict_measured_to_budget(
    buckets: Vec<(std::path::PathBuf, SystemTime, DirSizeSample)>,
    budget_bytes: u64,
) -> Result<Vec<(std::path::PathBuf, DirSizeSample)>, std::path::PathBuf> {
    if let Some((path, _, _)) = buckets.iter().find(|(_, _, sample)| sample.truncated) {
        return Err(path.clone());
    }

    let exact_buckets = buckets
        .iter()
        .map(|(path, mtime, sample)| (path.clone(), *mtime, sample.bytes))
        .collect();
    let evicted = evict_to_budget_core(exact_buckets, budget_bytes);
    Ok(evicted
        .into_iter()
        .map(|(path, bytes)| {
            (
                path,
                DirSizeSample {
                    bytes,
                    truncated: false,
                },
            )
        })
        .collect())
}

/// Pure-logic core for size-budget eviction. Takes `(path, mtime, size)`
/// tuples instead of `DirEntry` so unit tests can inject deterministic
/// mtimes without filesystem manipulation. The retained set is always the
/// largest newest-first prefix that fits; the remaining suffix is returned
/// for eviction oldest-first.
#[cfg(test)]
fn evict_to_budget_core(
    mut buckets: Vec<(std::path::PathBuf, SystemTime, u64)>,
    budget_bytes: u64,
) -> Vec<(std::path::PathBuf, u64)> {
    buckets.sort_by_key(|b| std::cmp::Reverse(b.1));

    let mut cumulative: u64 = 0;
    let mut retained = 0;
    for (_, _, size) in &buckets {
        match cumulative.checked_add(*size) {
            Some(next) if next <= budget_bytes => {
                cumulative = next;
                retained += 1;
            }
            _ => break,
        }
    }

    buckets
        .into_iter()
        .skip(retained)
        .rev()
        .map(|(path, _, size)| (path, size))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_format_size() {
        assert_eq!(format_size(0), "0B");
        assert_eq!(format_size(512), "512B");
        assert_eq!(format_size(1024), "1.0KB");
        assert_eq!(format_size(1536), "1.5KB");
        assert_eq!(format_size(1048576), "1.0MB");
        assert_eq!(
            format_size_sample(DirSizeSample {
                bytes: 1048576,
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

    /// Newest buckets stay under the budget; older overflow gets evicted.
    /// Pure-logic test — no filesystem manipulation, deterministic.
    #[test]
    fn evict_to_budget_core_keeps_newest_within_limit() {
        let now = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let buckets = vec![
            (
                std::path::PathBuf::from("A_oldest"),
                now - std::time::Duration::from_secs(30),
                100,
            ),
            (
                std::path::PathBuf::from("B_middle"),
                now - std::time::Duration::from_secs(20),
                100,
            ),
            (
                std::path::PathBuf::from("C_newest"),
                now - std::time::Duration::from_secs(10),
                100,
            ),
        ];

        // Budget 250 B fits B + C (200 B newest), evicts A.
        let evicted = evict_to_budget_core(buckets.clone(), 250);
        assert_eq!(evicted.len(), 1);
        assert_eq!(
            evicted[0].0.file_name().unwrap().to_string_lossy(),
            "A_oldest"
        );
    }

    /// Budget so tight it cannot hold even the newest single bucket: every
    /// bucket gets evicted.
    #[test]
    fn evict_to_budget_core_evicts_everything_when_budget_too_small() {
        let now = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let buckets = vec![(std::path::PathBuf::from("only"), now, 1_000)];
        let evicted = evict_to_budget_core(buckets, 100);
        assert_eq!(evicted.len(), 1);
    }

    #[test]
    fn evict_to_budget_core_never_keeps_older_bucket_after_newer_overflow() {
        let now = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let buckets = vec![
            (
                std::path::PathBuf::from("older-small"),
                now - std::time::Duration::from_secs(10),
                50,
            ),
            (std::path::PathBuf::from("newest-oversized"), now, 1_000),
        ];

        let evicted = evict_to_budget_core(buckets, 100);

        assert_eq!(
            evicted
                .iter()
                .map(|(path, _)| path.as_path())
                .collect::<Vec<_>>(),
            vec![
                std::path::Path::new("older-small"),
                std::path::Path::new("newest-oversized"),
            ],
            "once a newer bucket overflows, no older bucket may be retained"
        );
    }

    /// Budget large enough to hold everything: no eviction.
    #[test]
    fn evict_to_budget_core_keeps_all_when_under_budget() {
        let now = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let buckets = vec![
            (
                std::path::PathBuf::from("a"),
                now - std::time::Duration::from_secs(10),
                100,
            ),
            (
                std::path::PathBuf::from("b"),
                now - std::time::Duration::from_secs(5),
                100,
            ),
        ];
        let evicted = evict_to_budget_core(buckets, 10_000);
        assert!(evicted.is_empty());
    }

    #[test]
    fn evict_measured_to_budget_rejects_truncated_measurements() {
        let path = std::path::PathBuf::from("too-large-to-measure-exactly");
        let buckets = vec![(
            path.clone(),
            SystemTime::UNIX_EPOCH,
            DirSizeSample {
                bytes: 100,
                truncated: true,
            },
        )];

        assert_eq!(evict_measured_to_budget(buckets, 50), Err(path));
    }

    #[test]
    fn evict_to_budget_rejects_unreadable_bucket_recency() {
        let temp = TempDir::new().expect("create cache root");
        let bucket = temp.path().join("removed-before-mtime");
        fs::create_dir(&bucket).expect("create bucket");
        let entry = fs::read_dir(temp.path())
            .expect("read cache root")
            .next()
            .expect("bucket entry")
            .expect("read bucket entry");
        fs::remove_dir(&bucket).expect("remove bucket before mtime read");

        assert_eq!(evict_to_budget(&[&entry], 0), Err(bucket));
    }

    #[test]
    fn removal_summary_counts_only_successfully_removed_bytes() {
        let temp = TempDir::new().expect("create temp dir");
        let present = temp.path().join("present");
        let missing = temp.path().join("missing");
        fs::create_dir(&present).expect("create removable bucket");
        fs::write(present.join("payload"), [1_u8; 4]).expect("write actual bytes");

        let summary = remove_candidates(&[
            (
                present,
                DirSizeSample {
                    bytes: 4,
                    truncated: false,
                },
            ),
            (
                missing,
                DirSizeSample {
                    bytes: 999,
                    truncated: false,
                },
            ),
        ]);

        assert_eq!(summary.removed, 1);
        assert_eq!(summary.failed, 1);
        assert_eq!(summary.freed.bytes, 4);
        assert!(!summary.freed.truncated);
    }

    #[test]
    #[cfg(unix)]
    fn hardlinked_payloads_count_once_and_unlinking_aliases_does_not_claim_freed_bytes() {
        let temp = TempDir::new().expect("cache fixture");
        let object = temp.path().join("object.json");
        fs::write(&object, [1_u8; 128]).expect("object");
        let first = temp.path().join("first");
        let second = temp.path().join("second");
        fs::create_dir(&first).expect("first bucket");
        fs::create_dir(&second).expect("second bucket");
        fs::hard_link(&object, first.join("snapshot.json")).expect("first alias");
        fs::hard_link(&object, first.join("latest.json")).expect("latest alias");
        fs::hard_link(&object, second.join("snapshot.json")).expect("second alias");
        assert_eq!(dir_size(&first).bytes, 128);
        let mut seen = HashSet::new();
        assert_eq!(dir_size_shared(&first, &mut seen).bytes, 128);
        assert_eq!(dir_size_shared(&second, &mut seen).bytes, 0);
        let entries: Vec<_> = fs::read_dir(temp.path())
            .expect("entries")
            .map(|entry| entry.expect("entry"))
            .filter(|entry| entry.path().is_dir())
            .collect();
        let borrowed: Vec<_> = entries.iter().collect();
        assert!(
            evict_to_budget(&borrowed, 128)
                .expect("exact physical budget")
                .is_empty()
        );
        let summary = remove_candidates(&[
            (first.clone(), dir_size(&first)),
            (second.clone(), dir_size(&second)),
        ]);
        assert_eq!(summary.removed, 2);
        assert_eq!(
            summary.freed.bytes, 0,
            "the shared object still owns the bytes"
        );
        assert_eq!(fs::read(&object).expect("retained payload").len(), 128);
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
        let sidecars: Vec<_> = ["snapshot.db-wal", "snapshot.db-shm"]
            .map(|name| db.with_file_name(name))
            .into_iter()
            .filter(|path| path.exists())
            .collect();
        let projects = cache.path().join("projects");
        let sweep = sweep_sqlite_stores(cache.path(), true, &HashSet::new());
        assert_eq!(sweep.skipped_active.len(), 1);
        assert!(matches!(
            handle_clean(true, None, None, None, true),
            DispatchResult::Exit(0)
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
    fn relative_cache_clean_preserves_active_generation_and_authored_config() {
        let _legacy_json = crate::snapshot::test_env::legacy_json_publication();
        let project = TempDir::new().expect("project");
        let root = project.path().canonicalize().expect("root");
        let _guard = crate::snapshot::test_env::EnvVarGuard::set_path(
            "LOCT_CACHE_DIR",
            Path::new(".loctree"),
        );
        let namespace = root.join(".loctree");
        fs::create_dir(&namespace).expect("config directory");
        let config = "[cache]\nauto_clean=false\nmax_size='1GB'\n";
        fs::write(namespace.join("config.toml"), config).expect("authored config");
        fs::write(namespace.join("suppressions.toml"), "# user suppressions\n")
            .expect("suppressions");
        fs::write(namespace.join("loctree-fail.md"), "# retained feedback\n").expect("feedback");
        fs::write(namespace.join("notes.json"), "{\"authored\":true}").expect("authored notes");
        let snapshot = Snapshot::new(vec![root.display().to_string()]);
        snapshot.save(&root).expect("publish relative snapshot");
        assert!(matches!(
            handle_clean_project(&root, &namespace.join("projects"), false, true),
            DispatchResult::Exit(2)
        ));
        assert!(Snapshot::snapshot_path(&root).exists());
        drop(snapshot);
        assert!(matches!(
            handle_clean_project(&root, &namespace.join("projects"), false, true),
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
            !fs::read_dir(namespace.join("objects"))
                .expect("objects")
                .any(|entry| entry.expect("entry").path().is_dir()),
            "released relative payload must be swept in its own namespace"
        );
    }

    #[test]
    #[serial_test::serial]
    fn relative_cache_clean_keeps_unreferenced_active_baseline_object() {
        let _legacy_json = crate::snapshot::test_env::legacy_json_publication();
        let project = TempDir::new().expect("project");
        let root = project.path().canonicalize().expect("root");
        let _guard = crate::snapshot::test_env::EnvVarGuard::set_path(
            "LOCT_CACHE_DIR",
            Path::new(".loctree"),
        );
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
            handle_clean_project(&root, &namespace.join("projects"), false, true),
            DispatchResult::Exit(0)
        ));
        let objects = fs::read_dir(namespace.join("objects"))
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
            handle_clean_project(&root, &namespace.join("projects"), false, true),
            DispatchResult::Exit(0)
        ));
        assert!(
            !fs::read_dir(namespace.join("objects"))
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
    fn handle_clean_max_size_aborts_without_deletion_while_writer_holds_lock() {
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

        match handle_clean(false, None, None, Some("1B"), true) {
            DispatchResult::Exit(2) => {}
            DispatchResult::Exit(code) => {
                panic!("expected fail-closed exit 2, got exit {code}")
            }
            DispatchResult::ShowHelp
            | DispatchResult::ShowLegacyHelp
            | DispatchResult::ShowFullHelp
            | DispatchResult::ShowVersion
            | DispatchResult::Continue(_) => {
                panic!("expected fail-closed exit 2, got non-exit dispatch result")
            }
        }

        assert!(
            bucket_a.exists() && bucket_b.exists(),
            "contended cleanup must not delete any measured bucket"
        );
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
            "global --all must not scan repo-local context-atlas runs"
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
}
