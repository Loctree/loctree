//! Immutable, content-addressed snapshot payloads with small checkout views.
//! Lock order: callers may hold a project lock, then the store lock. The store
//! never acquires a project lock. GC uses nonblocking object locks and fails
//! closed on incomplete enumeration. A Snapshot clone retains its object lease.
use super::*;
use crate::git_snapshot::snapshot_inputs_portable;
use crate::git_snapshot::{SNAPSHOT_STORE_ROOT, rebind_cached_snapshot_root, rebind_snapshot_root};
use std::io::Read;

pub(super) const VIEW: &str = "snapshot.view.json";
const MAX_ENTRIES: usize = 100_000;
const MAX_HINTS: usize = 4096;

#[path = "snapshot_store_inventory.rs"]
mod inventory;
#[path = "snapshot_store_legacy.rs"]
mod legacy;
#[path = "snapshot_store_views.rs"]
mod views;

#[derive(Debug)]
pub struct SnapshotLease {
    _file: File,
    _view: Option<File>,
    id: String,
}

impl SnapshotLease {
    fn pin_view(mut self, path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        lock_file_bounded(&file, path, true, LockRole::Reader)?;
        self._view = Some(file);
        Ok(self)
    }
}

impl Drop for SnapshotLease {
    fn drop(&mut self) {
        // Explicitly issue flock(LOCK_UN) before close(fd) so filesystems with
        // asynchronous FUSE/overlay release paths drop the advisory lease synchronously.
        if let Some(view) = self._view.as_ref() {
            let _ = FileExt::unlock(view);
        }
        let _ = FileExt::unlock(&self._file);
    }
}

pub(crate) type ProjectLinkInputs = Vec<crate::analyzer::link_inputs::LinkInputs>;

/// Clones share an immutable lease, but each owner replaces its own slot.
#[derive(Debug, Default)]
pub struct LeaseHandle {
    pub(super) scan_inputs_changed: bool,
    pub(super) query_scan_id: Option<String>,
    pub(super) committed_revision: Option<crate::snapshot_db::SnapshotRevision>,
    pub(super) source_inventory: Option<String>,
    pub(super) source_stamps: BTreeMap<String, String>,
    pub(crate) link_inputs: Option<std::sync::Arc<ProjectLinkInputs>>,
    activity: Option<std::sync::Arc<SnapshotCacheLock>>,
    held: std::sync::Mutex<Option<std::sync::Arc<SnapshotLease>>>,
}
impl Clone for LeaseHandle {
    fn clone(&self) -> Self {
        let held = match self.held.lock() {
            Ok(held) => held.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        };
        Self {
            scan_inputs_changed: self.scan_inputs_changed,
            query_scan_id: self.query_scan_id.clone(),
            committed_revision: self.committed_revision.clone(),
            source_inventory: self.source_inventory.clone(),
            source_stamps: BTreeMap::new(),
            link_inputs: self.link_inputs.clone(),
            activity: self.activity.clone(),
            held: std::sync::Mutex::new(held),
        }
    }
}
impl LeaseHandle {
    pub(super) fn set_activity(&mut self, lock: Option<SnapshotCacheLock>) {
        self.activity = lock.map(std::sync::Arc::new);
    }

    fn object_id(&self) -> io::Result<Option<String>> {
        Ok(self
            .held
            .lock()
            .map_err(|_| io::Error::other("snapshot lease poisoned"))?
            .as_ref()
            .map(|l| l.id.clone()))
    }
    fn replace(&self, lease: SnapshotLease) -> io::Result<()> {
        *self
            .held
            .lock()
            .map_err(|_| io::Error::other("snapshot lease poisoned"))? =
            Some(std::sync::Arc::new(lease));
        Ok(())
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct View {
    object: String,
    payload_sha256: String,
    origin_root: PathBuf,
    checkout_root: PathBuf,
    metadata: SnapshotMetadata,
    mtimes: Vec<u64>,
    #[serde(default)]
    portable_inputs: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    link_inputs: Option<ProjectLinkInputs>,
}

fn base(root: &Path) -> PathBuf {
    let path = cache_base_dir();
    if path.is_relative() {
        root.join(path)
    } else {
        path
    }
}

fn store_lock(root: &Path) -> io::Result<File> {
    lock_base(&base(root))
}

fn lock_base(base: &Path) -> io::Result<File> {
    let dir = base.join("objects");
    fs::create_dir_all(&dir)?;
    let lock_path = dir.join(".store.lock");
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)?;
    lock_file_bounded(&file, &lock_path, false, LockRole::Writer)?;
    record_lock_owner(&file);
    Ok(file)
}

fn read_lock(root: &Path, read_only: bool) -> io::Result<File> {
    if !read_only {
        return store_lock(root);
    }
    let lock_path = base(root).join("objects/.store.lock");
    let file = File::open(&lock_path)?;
    lock_file_bounded(&file, &lock_path, true, LockRole::Reader)?;
    Ok(file)
}

/// Pin before deserializing, so cleanup cannot retire an in-flight read.
pub(super) fn pin_path(
    root: &Path,
    path: &Path,
    read_only: bool,
) -> io::Result<Option<SnapshotLease>> {
    let view = path.with_file_name(VIEW);
    if !view.try_exists()? {
        let file = File::open(path)?;
        lock_file_bounded(&file, path, true, LockRole::Reader)?;
        if !read_only && path.starts_with(project_cache_dir(root)) {
            let marker = path.with_file_name("snapshot.used");
            let recent = marker
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age < Duration::from_secs(60));
            if !recent {
                write_atomic(&marker, b"")?;
            }
        }
        return Ok(Some(SnapshotLease {
            _file: file,
            _view: None,
            id: String::new(),
        }));
    }
    let _store = read_lock(root, read_only)?;
    let bytes = crate::fs_utils::read_within(&project_cache_dir(root), &view)?;
    let view: View = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
    lease(root, &view.object)?
        .pin_view(&path.with_file_name(VIEW))
        .map(Some)
}

pub(super) fn adopt_read_lease(snapshot: &Snapshot, held: Option<SnapshotLease>) -> io::Result<()> {
    if let Some(held) = held {
        snapshot.cache_lease.replace(held)?;
    }
    Ok(())
}

/// Only index scans whose collection profile is the canonical query universe.
/// Custom extension/ignore/depth/library flags must never seed a default read.
pub(super) fn default_scan_key(
    root: &Path,
    roots: &[PathBuf],
    parsed: &ParsedArgs,
) -> Option<String> {
    if roots.len() != 1 {
        return None;
    }
    let expected = unified_scan_args(&roots[0], false);
    let config = crate::config::LoctreeConfig::load(&roots[0]);
    if parsed.extensions != expected.extensions
        || parsed.ignore_patterns != expected.ignore_patterns
        || parsed.py_roots != expected.py_roots
        || parsed.show_hidden
        || !parsed.use_gitignore
        || parsed.scan_all
        || parsed.include_ignored
        || parsed.max_depth.is_some()
        || parsed.analyze_limit != expected.analyze_limit
        || parsed.tauri_preset != expected.tauri_preset
        || parsed.library_mode != (expected.library_mode || config.library_mode)
        || (!parsed.library_example_globs.is_empty()
            && parsed.library_example_globs != config.library_example_globs)
        || parsed.python_library != expected.python_library
        || parsed.ignore_symbols != expected.ignore_symbols
    {
        return None;
    }
    input_key(root, &roots[0]).ok()
}

pub(super) fn default_profile(roots: &[PathBuf]) -> io::Result<String> {
    let roots = canonical_roots_for_scan_metadata(roots);
    let Some(root) = roots.first() else {
        return Ok(String::new());
    };
    let mut parsed = unified_scan_args(root, false);
    let config = crate::config::LoctreeConfig::load(root);
    parsed.library_mode |= config.library_mode;
    if parsed.library_mode && parsed.library_example_globs.is_empty() {
        parsed.library_example_globs = config.library_example_globs.clone();
    }
    analysis_profile(&roots, &parsed, &config)
}

pub(super) fn analysis_profile(
    roots: &[PathBuf],
    parsed: &ParsedArgs,
    config: &crate::config::LoctreeConfig,
) -> io::Result<String> {
    let Some(root) = roots.first() else {
        return Ok(String::new());
    };
    let settings = analysis_settings(root, parsed, config);
    let mut hash = Sha256::new();
    hash.update(b"loctree-analysis-profile-v1\0");
    hash.update(serde_json::to_vec(&settings).map_err(io::Error::other)?);
    // Resolver files have their own scoped receipts. A change to a JS
    // config need not invalidate cached Rust syntax.
    Ok(sha256_hex(hash.finalize()))
}

/// Only settings supplied by the program or user. Checkout files (including
/// local configuration and resolver inputs) may change during a shared scan.
pub fn query_environment(root: &Path, force_non_git: bool) -> String {
    let config = crate::config::LoctreeConfig::load_user();
    let parsed = ParsedArgs {
        library_mode: config.library_mode,
        library_example_globs: config.library_example_globs.clone(),
        ..Default::default()
    };
    let settings = analysis_settings(root, &parsed, &config);
    let mut hash = Sha256::new();
    hash.update(settings.to_string().as_bytes());
    hash.update([u8::from(
        crate::analyzer::rust::expand::expansion_requested(),
    )]);
    hash.update([
        u8::from(force_non_git),
        u8::from(legacy_json_publish_enabled()),
        u8::from(super::non_git_scan_allowed()),
    ]);
    for name in [
        "LOCT_NO_GITIGNORE",
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_CONFIG",
        "GIT_CONFIG_GLOBAL",
        "GIT_CONFIG_SYSTEM",
        "GIT_CONFIG_NOSYSTEM",
    ] {
        if let Some(value) = std::env::var_os(name) {
            let bytes = value.as_encoded_bytes();
            hash.update(name.as_bytes());
            hash.update((bytes.len() as u64).to_le_bytes());
            hash.update(bytes);
        }
    }
    sha256_hex(hash.finalize())
}

fn analysis_settings(
    root: &Path,
    parsed: &ParsedArgs,
    config: &crate::config::LoctreeConfig,
) -> serde_json::Value {
    let canonical = canonicalize_existing_ancestor(root);
    let path = |value: &str| {
        let p = Path::new(value);
        if !p.is_absolute() {
            return value.to_owned();
        }
        p.strip_prefix(root)
            .or_else(|_| p.strip_prefix(&canonical))
            .map(|p| {
                Path::new(SNAPSHOT_STORE_ROOT)
                    .join(p)
                    .to_string_lossy()
                    .into_owned()
            })
            .unwrap_or_else(|_| value.to_owned())
    };
    let mut extensions = parsed
        .extensions
        .as_ref()
        .map(|set| set.iter().cloned().collect::<Vec<_>>());
    if let Some(values) = &mut extensions {
        values.sort();
    }
    let mut ignore_symbols = parsed
        .ignore_symbols
        .as_ref()
        .map(|set| set.iter().cloned().collect::<Vec<_>>());
    if let Some(values) = &mut ignore_symbols {
        values.sort();
    }
    serde_json::json!({
        // Older scanners require per-file raw fragments. A distinct profile
        // forces them to reparse rather than reuse fragment-free analyses.
        "symbol_storage": "snapshot-graph-replay-v1",
        "extensions": extensions,
        "ignore_patterns": parsed.ignore_patterns.iter().map(|v| path(v)).collect::<Vec<_>>(),
        "ignore_symbols": ignore_symbols,
        "ignore_symbols_preset": parsed.ignore_symbols_preset,
        "focus_patterns": parsed.focus_patterns,
        "exclude_report_patterns": parsed.exclude_report_patterns,
        "gitignore": parsed.use_gitignore,
        "max_depth": parsed.max_depth,
        "show_hidden": parsed.show_hidden,
        "scan_all": parsed.scan_all,
        "include_ignored": parsed.include_ignored,
        "analyze_limit": parsed.analyze_limit,
        "py_roots": parsed.py_roots.iter().map(|p| path(&p.to_string_lossy())).collect::<Vec<_>>(),
        "library_mode": parsed.library_mode,
        "library_globs": parsed.library_example_globs,
        "python_library": parsed.python_library,
        "tauri_preset": parsed.tauri_preset,
        "styles_preset": parsed.styles_preset,
        "parser": config.parser_strategy(),
        "command_macros": config.tauri.command_macros,
        "dom_exclusions": config.tauri.dom_exclusions,
        "non_invoke_exclusions": config.tauri.non_invoke_exclusions,
        "invalid_command_names": config.tauri.invalid_command_names,
        "event_wrappers": config.event_wrappers,
        "event_aliases": env::var("LOCT_EVENT_ALIASES").unwrap_or_default(),
        "deep_index": cfg!(feature="deep-index"),
        "deep_index_macos": cfg!(feature="deep-index-macos"),
        "indexstore": env::var("LOCTREE_INDEXSTORE_PATH").unwrap_or_default(),
        "indexstore_dump": env::var("LOCTREE_INDEXSTORE_DUMP").unwrap_or_default(),
    })
}

fn valid_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

fn object_dir(root: &Path, id: &str) -> io::Result<PathBuf> {
    if !valid_id(id) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid snapshot object id",
        ));
    }
    let path = base(root).join("objects").join(id);
    validate_cache_path_for_root(root, &path)?;
    Ok(path)
}

fn lease(root: &Path, id: &str) -> io::Result<SnapshotLease> {
    let lease_path = object_dir(root, id)?.join("lease");
    let file = OpenOptions::new().read(true).open(&lease_path)?;
    lock_file_bounded(&file, &lease_path, true, LockRole::Reader)?;
    Ok(SnapshotLease {
        _file: file,
        _view: None,
        id: id.to_owned(),
    })
}

struct HashWriter<W> {
    inner: W,
    hash: Sha256,
}
impl<W: Write> Write for HashWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(bytes)?;
        self.hash.update(&bytes[..n]);
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn payload_is_valid(dir: &Path) -> io::Result<bool> {
    let payload = dir.join(SNAPSHOT_FILE);
    if !payload.try_exists()? {
        return Ok(false);
    }
    let expected = fs::read_to_string(dir.join("sha256"))?;
    let mut file = File::open(payload)?;
    let mut digest = HashWriter {
        inner: io::sink(),
        hash: Sha256::new(),
    };
    io::copy(&mut file, &mut digest)?;
    Ok(sha256_hex(digest.hash.finalize()) == expected)
}

/// Publish a hardlink by atomic rename. Never overwrite a shared inode in place.
pub(super) fn link_atomic(src: &Path, dst: &Path) -> io::Result<()> {
    if src.symlink_metadata()?.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "snapshot aliases cannot mirror symlinks",
        ));
    }
    let parent = dst
        .parent()
        .ok_or_else(|| io::Error::other("snapshot alias needs a parent"))?;
    fs::create_dir_all(parent)?;
    let tmp = tempfile::Builder::new()
        .prefix("loctree_link_")
        .tempfile_in(parent)?;
    let path = tmp.into_temp_path();
    fs::remove_file(&path)?;
    fs::hard_link(src, &path)?;
    fs::rename(&path, dst)?;
    Ok(())
}

/// Hash complete typed components, projecting one file at a time. In
/// particular, do not deep-clone hundreds of MB of all source contexts beside
/// the resident graph merely to normalize a handful of path fields.
fn payload_id(snapshot: &Snapshot, root: &Path) -> io::Result<String> {
    // Exhaustive on purpose: a future persisted field must join this hash.
    let Snapshot {
        metadata,
        files,
        edges,
        export_index,
        command_bridges,
        event_bridges,
        barrels,
        semantic_facts,
        symbol_graph,
        scan_diagnostics,
        cache_lease: _,
    } = snapshot;
    let mut digest = HashWriter {
        inner: io::sink(),
        hash: Sha256::new(),
    };
    digest.hash.update(b"loctree-immutable-object-v1\0");
    let mut empty = Snapshot::new(Vec::new());
    empty.metadata = SnapshotMetadata::default();
    let project = |part: &mut Snapshot, digest: &mut HashWriter<io::Sink>| -> io::Result<()> {
        rebind_snapshot_root(part, root, Path::new(SNAPSHOT_STORE_ROOT))?;
        serde_json::to_writer(digest, part).map_err(io::Error::other)
    };
    {
        let mut part = empty.clone();
        part.metadata = metadata.clone();
        part.metadata.roots = canonical_roots_for_scan_metadata(
            &part
                .metadata
                .roots
                .iter()
                .map(PathBuf::from)
                .collect::<Vec<_>>(),
        )
        .iter()
        .map(|p| p.display().to_string())
        .collect();
        part.metadata.generated_at.clear();
        part.metadata.scan_duration_ms = 0;
        part.metadata.git_branch = None;
        part.metadata.git_commit = None;
        part.metadata.git_scan_id = None;
        project(&mut part, &mut digest)?;
    }
    for file in files {
        let mut part = empty.clone();
        part.files.push(file.clone());
        part.files[0].mtime = 0;
        project(&mut part, &mut digest)?;
    }
    macro_rules! component {
        ($field:ident) => {{
            let mut part = empty.clone();
            part.$field = (*$field).clone();
            project(&mut part, &mut digest)?;
        }};
    }
    component!(edges);
    component!(export_index);
    component!(command_bridges);
    component!(event_bridges);
    component!(barrels);
    component!(semantic_facts);
    component!(symbol_graph);
    component!(scan_diagnostics);
    Ok(sha256_hex(digest.hash.finalize()))
}

pub(super) fn publish(snapshot: &Snapshot, root: &Path, path: &Path) -> io::Result<()> {
    let id = payload_id(snapshot, root)?;
    let _store = store_lock(root)?;
    let dir = object_dir(root, &id)?;
    let policy = crate::config::LoctreeConfig::load_user().cache;
    // Pin a reusable object before pressure cleanup. A no-op scan must not
    // evict and rewrite the very payload it is about to select.
    let existing = if dir.join(SNAPSHOT_FILE).try_exists()? {
        let _ = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(dir.join("lease"))?;
        Some(lease(root, &id)?)
    } else {
        None
    };
    if let Err(error) = auto_clean_locked(root, &policy) {
        eprintln!("[loct][warn] Pre-publication cache cleanup skipped: {error}");
    }
    fs::create_dir_all(&dir)?;
    // This permanent lock inode precedes payload publication and survives
    // payload repair, so readers never lose their lease to a replacement lock.
    let _ = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(dir.join("lease"))?;
    let held = match existing {
        Some(held) => held,
        None => lease(root, &id)?,
    };
    let payload = dir.join(SNAPSHOT_FILE);
    if !payload_is_valid(&dir)? {
        let tmp = tempfile::Builder::new()
            .prefix("loctree_tmp_")
            .tempfile_in(&dir)?;
        let mut writer = HashWriter {
            inner: io::BufWriter::new(tmp),
            hash: Sha256::new(),
        };
        serde_json::to_writer_pretty(&mut writer, snapshot).map_err(|error| {
            io::Error::new(
                error.io_error_kind().unwrap_or(io::ErrorKind::InvalidData),
                error,
            )
        })?;
        writer.flush()?;
        let digest = sha256_hex(writer.hash.finalize());
        let tmp = writer.inner.into_inner().map_err(io::Error::other)?;
        write_atomic(&dir.join("root"), root.to_string_lossy().as_bytes())?;
        write_atomic(&dir.join("sha256"), digest)?;
        tmp.persist(&payload).map_err(|e| e.error)?;
    }
    let payload_sha256 = fs::read_to_string(dir.join("sha256"))?;
    let mut metadata = Snapshot::new(Vec::new());
    metadata.metadata = snapshot.metadata.clone();
    metadata.metadata.roots = canonical_roots_for_scan_metadata(
        &metadata
            .metadata
            .roots
            .iter()
            .map(PathBuf::from)
            .collect::<Vec<_>>(),
    )
    .iter()
    .map(|p| p.display().to_string())
    .collect();
    rebind_snapshot_root(&mut metadata, root, root)?;
    let view = View {
        object: id,
        payload_sha256,
        origin_root: PathBuf::from(fs::read_to_string(dir.join("root"))?),
        checkout_root: root.to_path_buf(),
        metadata: metadata.metadata,
        mtimes: snapshot.files.iter().map(|f| f.mtime).collect(),
        portable_inputs: snapshot_inputs_portable(snapshot),
        link_inputs: snapshot.cache_lease.link_inputs.as_deref().cloned(),
    };
    // Readers hold the project lock across both aliases, so they never observe
    // a view for one generation with the facts of another.
    link_atomic(&payload, path)?;
    write_atomic(
        &path.with_file_name(VIEW),
        serde_json::to_vec(&view).map_err(io::Error::other)?,
    )?;
    snapshot
        .cache_lease
        .replace(held.pin_view(&path.with_file_name(VIEW))?)?;
    touch(&dir)?;
    if let Err(error) = views::prune(root, &base(root), &policy, false) {
        eprintln!("[loct][warn] Historical cache view cleanup skipped: {error}");
    }
    if let Err(error) = auto_clean_locked(root, &policy) {
        eprintln!("[loct][warn] Automatic cache cleanup skipped: {error}");
    }
    Ok(())
}

fn touch(dir: &Path) -> io::Result<()> {
    let marker = dir.join("used");
    let recent = marker
        .metadata()
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age < Duration::from_secs(60));
    if !recent {
        write_atomic(&marker, b"")?;
    }
    Ok(())
}

pub(super) fn restore_view(
    snapshot: &mut Snapshot,
    root: &Path,
    path: &Path,
    content: &[u8],
    read_only: bool,
) -> io::Result<()> {
    // Old full snapshots remain readable. New views are verified against the
    // complete alias bytes before provenance is overlaid (crash fails closed).
    let view_path = path.with_file_name(VIEW);
    if !view_path.exists() {
        return Ok(());
    }
    let _store = read_lock(root, read_only)?;
    let bytes = crate::fs_utils::read_within(&project_cache_dir(root), &view_path)?;
    let view: View = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
    if sha256_hex(Sha256::digest(content)) != view.payload_sha256 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "snapshot payload/view generation mismatch; refresh snapshot",
        ));
    }
    rebind_cached_snapshot_root(snapshot, &view.origin_root, &view.checkout_root)?;
    snapshot.metadata = view.metadata;
    snapshot.cache_lease.link_inputs = view.link_inputs.map(std::sync::Arc::new);
    if snapshot.files.len() != view.mtimes.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "snapshot view file count mismatch",
        ));
    }
    for (file, mtime) in snapshot.files.iter_mut().zip(view.mtimes) {
        file.mtime = mtime;
    }
    snapshot.cache_lease.replace(lease(root, &view.object)?)?;
    if !read_only {
        touch(&object_dir(root, &view.object)?)?;
        if let Err(error) =
            auto_clean_locked(root, &crate::config::LoctreeConfig::load_user().cache)
        {
            eprintln!("[loct][warn] Automatic cache cleanup skipped: {error}");
        }
    }
    Ok(())
}

/// A conservative input fence: the canonical walk plus hidden configuration.
/// Hashes bytes in bounded memory, including dirty and newly created sources.
/// One root in one Git common directory only; multi-root scans stay isolated.
fn hash_tsconfig_inputs(scope: &Path, hash: &mut Sha256) -> io::Result<()> {
    let canonical_scope = canonicalize_existing_ancestor(scope);
    let scope = canonical_scope.as_path();
    fn has_absolute(value: &serde_json::Value) -> bool {
        match value {
            serde_json::Value::String(s) => Path::new(s).is_absolute(),
            serde_json::Value::Array(values) => values.iter().any(has_absolute),
            serde_json::Value::Object(values) => values.values().any(has_absolute),
            _ => false,
        }
    }
    let Some(mut path) = crate::analyzer::resolvers::find_tsconfig(scope) else {
        return Ok(());
    };
    let mut visited = HashSet::new();
    loop {
        if visited.len() >= 64 {
            return Err(io::Error::other("tsconfig dependency budget exceeded"));
        }
        let resolved = canonicalize_existing_ancestor(&path);
        if !visited.insert(resolved.clone()) {
            return Err(io::Error::other("cyclic tsconfig dependency"));
        }
        let identity = resolved.strip_prefix(scope).unwrap_or(&resolved);
        hash.update(b"tsconfig\0");
        hash.update(identity.to_string_lossy().as_bytes());
        hash.update([0]);
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                hash.update(b"missing");
                return Ok(());
            }
            Err(e) => return Err(e),
        };
        hash.update(text.len().to_le_bytes());
        hash.update(text.as_bytes());
        let value: serde_json::Value = match json_five::from_str(&text) {
            Ok(value) => value,
            Err(_) => {
                hash.update(b"unparsed-tsconfig");
                return Ok(());
            }
        };
        if value.get("compilerOptions").is_some_and(has_absolute) {
            // Absolute authored paths can name the producer's checkout even
            // when the extracted resolver represents its base URL relatively.
            hash.update(b"absolute-ts-config-scope\0");
            hash.update(scope.to_string_lossy().as_bytes());
        }
        let Some(extends) = value.get("extends").and_then(|v| v.as_str()) else {
            return Ok(());
        };
        let parent = path
            .parent()
            .ok_or_else(|| io::Error::other("tsconfig parent"))?;
        path = parent.join(extends);
    }
}

struct CapturedInputs {
    key: String,
    files: BTreeMap<String, (u64, Vec<u8>)>,
    stamps: BTreeMap<String, String>,
}

impl CapturedInputs {
    fn stamps_for(&self, snapshot: &Snapshot, scope: &Path) -> BTreeMap<String, String> {
        snapshot
            .files
            .iter()
            .filter_map(|file| {
                let path = resolve_snapshot_file_path(scope, &file.path);
                let relative = path.strip_prefix(scope).ok()?.to_str()?;
                let stamp = self.stamps.get(relative)?;
                let (_, digest) = self.files.get(relative)?;
                (sha256_hex(digest) == file.content_hash)
                    .then(|| (file.path.clone(), stamp.clone()))
            })
            .collect()
    }
}

pub(super) fn input_key(root: &Path, scope: &Path) -> io::Result<String> {
    capture_inputs(root, scope).map(|capture| capture.key)
}

fn capture_inputs(root: &Path, scope: &Path) -> io::Result<CapturedInputs> {
    if cfg!(feature = "deep-index") || cfg!(feature = "deep-index-macos") {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "deep index inputs require independent analysis",
        ));
    }
    let repo = git2::Repository::discover(root).map_err(io::Error::other)?;
    let workdir = repo
        .workdir()
        .ok_or_else(|| io::Error::other("bare repository"))?
        .canonicalize()?;
    let scope = scope.canonicalize()?;
    let relative = scope.strip_prefix(&workdir).map_err(io::Error::other)?;
    let common = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .output()?;
    if !common.status.success() {
        return Err(io::Error::other("Git common directory unavailable"));
    }
    let mut hash = Sha256::new();
    hash.update(b"loctree-shared-input-v2\0");
    hash.update(ANALYSIS_GENERATION.as_bytes());
    hash.update(common.stdout);
    hash.update(relative.to_string_lossy().as_bytes());
    hash_tsconfig_inputs(&scope, &mut hash)?;
    for key in [
        "LOCTREE_PARSER",
        "LOCT_EVENT_ALIASES",
        "LOCTREE_INDEXSTORE_PATH",
        "LOCTREE_INDEXSTORE_DUMP",
    ] {
        hash.update(key.as_bytes());
        hash.update(env::var(key).unwrap_or_default().as_bytes());
        hash.update([0]);
    }
    let parsed = unified_scan_args(&scope, false);
    let ignore = crate::fs_utils::build_ignore_matchers(&parsed.ignore_patterns, &scope);
    let options = crate::types::Options {
        extensions: None,
        ignore_paths: ignore.ignore_paths,
        ignore_globs: ignore.ignore_globs,
        use_gitignore: true,
        show_hidden: false,
        ..Default::default()
    };
    let checker = crate::fs_utils::GitIgnoreChecker::new(&scope);
    let mut files = Vec::new();
    crate::fs_utils::gather_files(
        &scope,
        &options,
        0,
        checker.as_ref(),
        &mut HashSet::new(),
        &mut files,
    )?;
    files.extend(
        [
            ".loctignore",
            ".loctreeignore",
            ".gitignore",
            ".loctree/suppressions.toml",
            ".cargo/config",
            ".cargo/config.toml",
            ".env",
            ".env.example",
        ]
        .into_iter()
        .map(|p| scope.join(p))
        .filter(|p| p.is_file()),
    );
    files.sort();
    files.dedup();
    if files.len() > MAX_ENTRIES {
        return Err(io::Error::other("shared input enumeration budget exceeded"));
    }
    let mut buffer = [0u8; 65536];
    let mut captured = BTreeMap::new();
    #[cfg(unix)]
    let mut stamps = BTreeMap::new();
    #[cfg(not(unix))]
    let stamps = BTreeMap::new();
    #[cfg(unix)]
    let cutoff = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .saturating_sub(2);
    for path in files {
        let canon = path.canonicalize()?;
        if !canon.starts_with(&scope) {
            return Err(io::Error::other(
                "external source needs independent analysis",
            ));
        }
        let relative = path.strip_prefix(&scope).map_err(io::Error::other)?;
        hash.update(relative.to_string_lossy().as_bytes());
        hash.update([0]);
        let mut file = File::open(&path)?;
        let before = file.metadata()?;
        let length = before.len();
        hash.update(length.to_le_bytes());
        let mut content_hash = Sha256::new();
        let mut observed = 0u64;
        loop {
            let n = file.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            content_hash.update(&buffer[..n]);
            observed = observed.saturating_add(n as u64);
        }
        let after = file.metadata()?;
        if observed != length || after.len() != length {
            return Err(scan_inputs_changed());
        }
        let relative = relative.to_string_lossy().into_owned();
        #[cfg(unix)]
        if let Some(stamp) = super::stable_source_stamp(&before, cutoff)
            && super::source_stamp(&after).as_ref() == Some(&stamp)
        {
            stamps.insert(relative.clone(), stamp);
        }
        let content_hash = content_hash.finalize();
        hash.update(&content_hash[..]);
        captured.insert(relative, (length, content_hash.to_vec()));
    }
    hash.update(default_profile(std::slice::from_ref(&scope))?.as_bytes());
    Ok(CapturedInputs {
        key: sha256_hex(hash.finalize()),
        files: captured,
        stamps,
    })
}

/// Compute the reuse fence from the exact bytes contributing to a validated
/// input key. Reading the tree again could certify old facts with newer bytes.
fn captured_fence(
    snapshot: &Snapshot,
    scope: &Path,
    captured: &CapturedInputs,
) -> io::Result<String> {
    fn field(hash: &mut Sha256, key: &str, value: &str) {
        hash.update(key.len().to_le_bytes());
        hash.update(key.as_bytes());
        hash.update(value.len().to_le_bytes());
        hash.update(value.as_bytes());
    }
    let mut hash = Sha256::new();
    field(&mut hash, "algorithm", REUSE_FENCE_ALGORITHM);
    field(
        &mut hash,
        "schema_version",
        schema_major_minor(&snapshot.metadata.schema_version),
    );
    field(
        &mut hash,
        "analysis_generation",
        &snapshot.metadata.analysis_generation,
    );
    let mut files: Vec<_> = snapshot.files.iter().collect();
    files.sort_by(|a, b| a.path.cmp(&b.path));
    let mut rows = String::new();
    for file in files {
        let path = resolve_snapshot_file_path(scope, &file.path);
        let relative = path
            .strip_prefix(scope)
            .map_err(io::Error::other)?
            .to_string_lossy();
        let (length, digest) = captured
            .files
            .get(relative.as_ref())
            .ok_or_else(|| io::Error::other("snapshot input outside captured universe"))?;
        field(&mut hash, "file", &file.path);
        field(&mut hash, "state", "present");
        hash.update(length.to_le_bytes());
        hash.update(digest);
        rows.push_str(&format!(
            "[FILE] present:{}\t{}\n",
            sha256_hex(digest),
            file.path
        ));
    }
    let mut body = format!(
        "[REUSE_FENCE] {}:{}\n{rows}",
        REUSE_FENCE_ALGORITHM,
        sha256_hex(hash.finalize())
    );
    snapshot.append_inventory_fence(&mut body);
    Ok(body)
}

pub(super) fn has_replacement_for_inputs(
    root: &Path,
    scope: &Path,
    previous: &crate::snapshot_db::SnapshotRevision,
) -> io::Result<bool> {
    if legacy_json_publish_enabled() {
        return Ok(false);
    }
    let Some(store) = crate::snapshot_db::CheckoutStore::open_read_only(root)? else {
        return Ok(false);
    };
    if store.revision()? == *previous {
        return Ok(false);
    }
    let Some(key) = crate::snapshot_db::stored_input_key(root)? else {
        return Ok(false);
    };
    Ok(input_key(root, scope).is_ok_and(|input| input == key))
}

pub(super) fn source_inventory(
    roots: &[PathBuf],
    parsed: &ParsedArgs,
) -> io::Result<Vec<Vec<String>>> {
    roots
        .iter()
        .map(|root| {
            let root = root.canonicalize()?;
            let paths = crate::analyzer::root_scan::scan_file_inventory(&root, parsed)?;
            inventory_paths(&root, &paths)
        })
        .collect()
}

pub(super) fn inventory_paths(root: &Path, paths: &[PathBuf]) -> io::Result<Vec<String>> {
    let mut paths = paths
        .iter()
        .map(|path| {
            let relative = path.strip_prefix(root).map_err(io::Error::other)?;
            Ok(normalize_snapshot_path(&relative.to_string_lossy()))
        })
        .collect::<io::Result<Vec<_>>>()?;
    paths.sort_unstable();
    paths.dedup();
    Ok(paths)
}

pub(super) fn inventory_digest(inventory: &[Vec<String>]) -> String {
    let mut hash = Sha256::new();
    hash.update(b"loctree-source-paths-v1");
    for paths in inventory {
        hash.update((paths.len() as u64).to_le_bytes());
        for path in paths {
            hash.update((path.len() as u64).to_le_bytes());
            hash.update(path.as_bytes());
        }
    }
    sha256_hex(hash.finalize())
}

#[derive(Debug)]
struct ScanInputDrift;

impl std::fmt::Display for ScanInputDrift {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Files changed during the scan.")
    }
}

impl std::error::Error for ScanInputDrift {}

pub(super) fn scan_inputs_changed() -> io::Error {
    io::Error::new(io::ErrorKind::WouldBlock, ScanInputDrift)
}

pub(super) fn is_scan_input_drift(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound
        || error
            .get_ref()
            .is_some_and(|source| source.is::<ScanInputDrift>())
}

pub(super) fn verify_scan_inputs(
    snapshot: &Snapshot,
    root: &Path,
    scope: &Path,
    expected_key: &str,
) -> io::Result<BTreeMap<String, String>> {
    let current = capture_inputs(root, scope)?;
    if current.key != expected_key {
        return Err(scan_inputs_changed());
    }
    if let Some(expected) = analysed_fence(snapshot)? {
        match captured_fence(snapshot, scope, &current) {
            Ok(observed) if observed != expected => return Err(scan_inputs_changed()),
            Ok(_) => {}
            // Some supported scan modes include special files outside the
            // shared lookup's universe. Check their parser bytes directly.
            Err(_) => {
                snapshot.compute_reuse_fence_with_hashes(scope, true)?;
            }
        }
    }
    Ok(current.stamps_for(snapshot, scope))
}

pub(super) fn analysed_fence(snapshot: &Snapshot) -> io::Result<Option<String>> {
    if snapshot
        .files
        .iter()
        .any(|file| file.content_hash.is_empty())
    {
        return Ok(None);
    }
    let mut files = BTreeMap::new();
    for file in &snapshot.files {
        if file.content_hash.len() != 64 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid analysed content hash",
            ));
        }
        let digest: io::Result<Vec<u8>> = file
            .content_hash
            .as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| {
                let text = std::str::from_utf8(pair).map_err(io::Error::other)?;
                u8::from_str_radix(text, 16).map_err(io::Error::other)
            })
            .collect();
        files.insert(file.path.clone(), (file.size, digest?));
    }
    captured_fence(
        snapshot,
        Path::new(""),
        &CapturedInputs {
            key: String::new(),
            files,
            stamps: BTreeMap::new(),
        },
    )
    .map(Some)
}

pub(super) fn can_reuse_mtime_cache(root: &Path) -> bool {
    match read_view(&Snapshot::snapshot_path(root).with_file_name(VIEW)) {
        Ok(Some(view)) => view.origin_root == view.checkout_root,
        Ok(None) => true,
        Err(_) => false,
    }
}

/// Register the JSON view while the publisher still holds the project lock.
pub(super) fn register_legacy_input(root: &Path, key: &str, snapshot: &Snapshot) -> io::Result<()> {
    let _store = store_lock(root)?;
    let view = fs::read(Snapshot::snapshot_path(root).with_file_name(VIEW))?;
    let binding: View = serde_json::from_slice(&view).map_err(io::Error::other)?;
    if snapshot.cache_lease.object_id()?.as_deref() != Some(binding.object.as_str()) {
        return Ok(()); // another writer published a different analysis
    }
    let dir = base(root).join("inputs");
    fs::create_dir_all(&dir)?;
    maintain_hints(
        &base(root),
        &crate::config::LoctreeConfig::load_user().cache,
        view.len() as u64,
    )?;
    write_atomic(&dir.join(format!("{key}.json")), view)
}

pub(crate) fn reuse_input(
    root: &Path,
    scope: &Path,
    _lock: &SnapshotCacheLock,
) -> io::Result<Option<Snapshot>> {
    validate_cache_base_for_root(scope)?;
    let activity = acquire_checkout_activity(root, false)?;
    if !crate::snapshot::legacy_json_publish_enabled() {
        return reuse_input_store(root, scope).map(|snapshot| {
            snapshot.map(|mut snapshot| {
                snapshot.cache_lease.set_activity(activity);
                snapshot
            })
        });
    }
    let key = input_key(root, scope)?;
    let _store = store_lock(root)?;
    let index = base(root).join("inputs").join(format!("{key}.json"));
    validate_cache_path_for_root(root, &index)?;
    let bytes = match fs::read(index) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut view: View = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
    if cache_key_root(&view.checkout_root) != cache_key_root(root) && !view.portable_inputs {
        return Ok(None);
    }
    let dir = object_dir(root, &view.object)?;
    let payload = dir.join(SNAPSHOT_FILE);
    validate_cache_path_for_root(root, &payload)?;
    let bytes = match crate::fs_utils::read_within(&base(root), &payload) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut snapshot: Snapshot = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
    snapshot.require_compatible_analysis()?;
    if sha256_hex(Sha256::digest(&bytes)) != view.payload_sha256 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "shared payload integrity mismatch",
        ));
    }
    rebind_cached_snapshot_root(&mut snapshot, &view.origin_root, root)?;
    let mut metadata = view.metadata.clone();
    let old_root = view.checkout_root.clone();
    let mut holder = Snapshot::new(vec![]);
    holder.metadata = metadata;
    rebind_cached_snapshot_root(&mut holder, &old_root, root)?;
    metadata = holder.metadata;
    let git = Snapshot::git_context_for(root);
    metadata.git_branch = git.branch;
    metadata.git_commit = git.commit;
    metadata.git_scan_id = git.scan_id;
    snapshot.metadata = metadata.clone();
    snapshot.cache_lease.link_inputs = view.link_inputs.clone().map(std::sync::Arc::new);
    if !snapshot.link_inputs_match(&[scope.canonicalize()?], false) {
        return Ok(None);
    }
    view.metadata = metadata;
    view.checkout_root = root.to_path_buf();
    view.mtimes = snapshot
        .files
        .iter()
        .map(|f| {
            fs::metadata(resolve_snapshot_file_path(scope, &f.path))
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|t| t.as_secs())
                .unwrap_or(0)
        })
        .collect();
    for (file, mtime) in snapshot.files.iter_mut().zip(&view.mtimes) {
        file.mtime = *mtime;
    }
    let parsed = unified_scan_args(scope, false);
    let paths = source_inventory(&[scope.to_path_buf()], &parsed)?;
    let captured = capture_inputs(root, scope)?;
    if captured.key != key {
        return Ok(None);
    }
    snapshot.cache_lease.source_inventory = Some(inventory_digest(&paths));
    let mut fence = captured_fence(&snapshot, scope, &captured)?;
    snapshot.cache_lease.source_stamps = captured.stamps_for(&snapshot, scope);
    snapshot.append_source_stamps(&mut fence);
    let path = Snapshot::snapshot_path(root);
    let held = lease(root, &view.object)?;
    link_atomic(&payload, &path)?;
    write_atomic(
        &path.with_file_name(VIEW),
        serde_json::to_vec(&view).map_err(io::Error::other)?,
    )?;
    snapshot
        .cache_lease
        .replace(held.pin_view(&path.with_file_name(VIEW))?)?;
    write_atomic(&snapshot.reuse_fence_path_for_snapshot(root), fence)?;
    Snapshot::refresh_latest_artifacts(root)?;
    touch(&dir)?;
    let policy = crate::config::LoctreeConfig::load_user().cache;
    if let Err(error) = views::prune(root, &base(root), &policy, false) {
        eprintln!("[loct][warn] Historical cache view cleanup skipped: {error}");
    }
    if let Err(error) = auto_clean_locked(root, &policy) {
        eprintln!("[loct][warn] Automatic cache cleanup skipped: {error}");
    }
    snapshot.cache_lease.set_activity(activity);
    Ok(Some(snapshot))
}

/// DB-first commit rebind: when the complete input key captured at scan time
/// still describes the worktree bytes, the committed store generation is
/// still true — only git provenance moved. Rebind HEAD inside the store and
/// serve it instead of rescanning. The key covers the whole scan universe
/// (every candidate file, present or not), so a commit that adds or removes
/// an indexed file changes the key and is never certified by the previous
/// snapshot — the guarantee the indexed-byte fence alone cannot give.
fn reuse_input_store(root: &Path, scope: &Path) -> io::Result<Option<Snapshot>> {
    let Some(stored) = crate::snapshot_db::stored_input_key(root)? else {
        return Ok(None);
    };
    let parsed = unified_scan_args(scope, false);
    let paths = source_inventory(&[scope.to_path_buf()], &parsed)?;
    let captured = capture_inputs(root, scope)?;
    if stored != captured.key {
        return Ok(None);
    }
    let Some((mut snapshot, _)) = Snapshot::load_from_checkout_store(root, false)? else {
        return Ok(None);
    };
    if !snapshot.analysis_profile_matches(&[scope.to_path_buf()])
        || !snapshot.link_inputs_match(&[scope.canonicalize()?], false)
    {
        return Ok(None);
    }
    snapshot.require_compatible_analysis()?;
    let git = Snapshot::git_context_for(root);
    snapshot.metadata.git_branch = git.branch;
    snapshot.metadata.git_commit = git.commit;
    snapshot.metadata.git_scan_id = git.scan_id;
    crate::snapshot_db::rebind_git_context(root, &snapshot.metadata)?;
    // Content fence for the rebound scan_id, from the exact captured bytes.
    // DB-first saves do not materialize the legacy `projects/<id>/<scan_id>/`
    // directory the fence lives in, so create it before the atomic write.
    snapshot.cache_lease.source_inventory = Some(inventory_digest(&paths));
    let mut fence = captured_fence(&snapshot, scope, &captured)?;
    snapshot.cache_lease.source_stamps = captured.stamps_for(&snapshot, scope);
    snapshot.append_source_stamps(&mut fence);
    let fence_path = snapshot.reuse_fence_path_for_snapshot(root);
    if let Some(parent) = fence_path.parent() {
        fs::create_dir_all(parent)?;
    }
    write_atomic(&fence_path, fence)?;
    Ok(Some(snapshot))
}

fn entries(dir: &Path, count: &mut usize) -> io::Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    match fs::read_dir(dir) {
        Ok(iter) => {
            for item in iter {
                let item = item?;
                *count += 1;
                if *count > MAX_ENTRIES {
                    return Err(io::Error::other(
                        "cache enumeration budget exceeded; cleanup skipped",
                    ));
                }
                if item.file_type()?.is_symlink() {
                    continue;
                }
                paths.push(item.path());
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    Ok(paths)
}

/// `payload_sha256` of the view published beside a JSON snapshot alias, or
/// `None` for legacy/hand-written payloads without a view. Binds the SQLite
/// checkout store to the exact JSON generation it mirrors.
pub(super) fn view_payload_sha256(snapshot_path: &Path) -> io::Result<Option<String>> {
    Ok(read_view(&snapshot_path.with_file_name(VIEW))?.map(|view| view.payload_sha256))
}

/// Metadata a JSON-served load overlays from the view (canonical roots,
/// checkout-rebound paths), so the SQLite mirror serves the same facts.
pub(super) fn view_metadata(snapshot_path: &Path) -> io::Result<Option<SnapshotMetadata>> {
    Ok(read_view(&snapshot_path.with_file_name(VIEW))?.map(|view| view.metadata))
}

fn read_view(path: &Path) -> io::Result<Option<View>> {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if file.metadata()?.len() > 16 * 1024 * 1024 {
        return Err(io::Error::other("snapshot view exceeds metadata budget"));
    }
    serde_json::from_reader(file)
        .map(Some)
        .map_err(io::Error::other)
}

fn bucket_views(bucket: &Path, count: &mut usize) -> io::Result<Vec<(PathBuf, View)>> {
    let mut views = Vec::new();
    if let Some(view) = read_view(&bucket.join(VIEW))? {
        views.push((bucket.to_path_buf(), view));
    }
    for dir in entries(bucket, count)?.into_iter().filter(|p| p.is_dir()) {
        if let Some(view) = read_view(&dir.join(VIEW))? {
            views.push((dir, view));
        }
    }
    Ok(views)
}

/// Probe a lock without keeping it. The explicit unlock also covers copies of
/// the descriptor in programs that another thread is just starting.
pub(crate) fn lock_is_free(file: &File) -> io::Result<bool> {
    let free = FileExt::try_lock_exclusive(file)?;
    if free {
        FileExt::unlock(file)?;
    }
    Ok(free)
}

/// Used by the established cache cleaner while its project lock is held.
/// Error means unknown activity and must prevent destructive cleanup.
pub fn bucket_is_active(bucket: &Path) -> io::Result<bool> {
    let namespace = if bucket
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|p| p == "projects")
    {
        bucket
            .parent()
            .and_then(Path::parent)
            .ok_or_else(|| io::Error::other("cache namespace"))?
    } else {
        bucket
    };
    for (_, view) in bucket_views(bucket, &mut 0)? {
        if !valid_id(&view.object) {
            return Err(io::Error::other("invalid object reference"));
        }
        let path = namespace.join("objects").join(view.object).join("lease");
        let file = match File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        if !lock_is_free(&file)? {
            return Ok(true);
        }
    }
    let mut locations = vec![bucket.to_path_buf()];
    locations.extend(entries(bucket, &mut 0)?.into_iter().filter(|p| p.is_dir()));
    for dir in locations {
        if dir.join(VIEW).try_exists()? {
            continue;
        }
        let file = match File::open(dir.join(SNAPSHOT_FILE)) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        if !lock_is_free(&file)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Hints are disposable and independently bounded, even while their payload is
/// pinned. New stores cannot accumulate enough hints to stall object inventory.
fn maintain_hints(
    namespace: &Path,
    policy: &crate::config::CacheConfig,
    incoming: u64,
) -> io::Result<()> {
    let dir = namespace.join("inputs");
    if !dir.try_exists()? {
        return Ok(());
    }
    let size = crate::config::parse_cache_size(&policy.max_size)
        .ok_or_else(|| io::Error::other("invalid cache.max_size"))?;
    let budget = (size / 16).clamp(1024 * 1024, 64 * 1024 * 1024);
    if incoming > budget {
        return Err(io::Error::other("input hint exceeds cache metadata budget"));
    }
    let max_age = crate::config::parse_cache_age(&policy.older_than)
        .ok_or_else(|| io::Error::other("invalid cache.older_than"))?;
    let mut items = Vec::new();
    let mut total = incoming;
    for entry in fs::read_dir(&dir)?.take(MAX_HINTS + 1) {
        let entry = entry?;
        let path = entry.path();
        if !path
            .file_stem()
            .and_then(|s| s.to_str())
            .is_some_and(valid_id)
            || path.extension().is_none_or(|s| s != "json")
            || !entry.file_type()?.is_file()
        {
            return Err(io::Error::other("unknown input hint entry; retained"));
        }
        let metadata = entry.metadata()?;
        let modified = metadata.modified()?;
        total = total.saturating_add(metadata.len());
        items.push((modified, metadata.len(), path));
    }
    items.sort_by_key(|(modified, _, _)| *modified);
    let mut remaining = items.len() + usize::from(incoming > 0);
    for (modified, bytes, path) in items {
        if modified.elapsed().unwrap_or_default().as_secs() >= max_age
            || total > budget
            || remaining > MAX_HINTS
        {
            fs::remove_file(path)?;
            total = total.saturating_sub(bytes);
            remaining -= 1;
        }
    }
    Ok(())
}

/// Drop only unreferenced, unleased shared objects after an explicit clean.
/// Input lookups are hints, never retention pins. Returns unique payload bytes.
pub fn sweep_orphan_objects(namespace: &Path) -> io::Result<u64> {
    let objects = namespace.join("objects");
    match objects.symlink_metadata() {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Err(io::Error::other("unsafe shared objects directory")),
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(err) => return Err(err),
    }
    if objects.join(".store.lock").is_symlink()
        || namespace.join("projects").is_symlink()
        || namespace.join("inputs").is_symlink()
    {
        return Err(io::Error::other("unsafe shared snapshot cache path"));
    }
    let _store = lock_base(namespace)?;
    let mut count = 0;
    let mut referenced = HashSet::new();
    // Project buckets are directories. A stray file beside them, such as
    // Finder's `.DS_Store`, is not a bucket. `read_dir` on that file is
    // ENOTDIR and would abort the sweep before any orphan is removed.
    for bucket in entries(&namespace.join("projects"), &mut count)?
        .into_iter()
        .filter(|path| path.is_dir())
    {
        for (_, view) in bucket_views(&bucket, &mut count)? {
            referenced.insert(view.object);
        }
    }
    // Relative-cache namespaces have their own flat and per-SHA bindings.
    for (_, view) in bucket_views(namespace, &mut count)? {
        referenced.insert(view.object);
    }
    let mut victims = Vec::new();
    for dir in entries(&objects, &mut count)? {
        let Some(id) = dir
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| valid_id(s))
        else {
            continue;
        };
        if referenced.contains(id) || !dir.symlink_metadata()?.is_dir() {
            continue;
        }
        // Older writers could stop before creating the lease or payload.
        // Store publication and reference lookup both hold the store lock.
        let lease = dir.join("lease");
        let file = match lease.symlink_metadata() {
            Ok(meta) if meta.is_file() => {
                let file = File::open(lease)?;
                if !FileExt::try_lock_exclusive(&file)? {
                    continue;
                }
                Some(file)
            }
            Ok(_) => continue,
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => return Err(err),
        };
        let metadata = match dir.join(SNAPSHOT_FILE).symlink_metadata() {
            Ok(meta) => meta,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                victims.push((dir, file, 0));
                continue;
            }
            Err(err) => return Err(err),
        };
        #[cfg(unix)]
        let size = {
            use std::os::unix::fs::MetadataExt;
            if metadata.nlink() == 1 {
                metadata.len()
            } else {
                0
            }
        };
        #[cfg(not(unix))]
        let size = metadata.len();
        victims.push((dir, file, size));
    }
    let mut freed = 0u64;
    for (dir, _held, size) in victims {
        fs::remove_dir_all(dir)?;
        freed = freed.saturating_add(size);
    }
    for path in entries(&namespace.join("inputs"), &mut count)? {
        if let Some(view) = read_view(&path)?
            && !namespace
                .join("objects")
                .join(&view.object)
                .join(SNAPSHOT_FILE)
                .try_exists()?
        {
            fs::remove_file(path)?;
        }
    }
    Ok(freed)
}

fn auto_clean_locked(root: &Path, policy: &crate::config::CacheConfig) -> io::Result<()> {
    if !policy.auto_clean {
        return Ok(());
    }
    let objects = base(root).join("objects");
    let marker = objects.join(".last-clean");
    let max_size = crate::config::parse_cache_size(&policy.max_size).ok_or_else(|| {
        io::Error::other("cache.max_size: use loct cache clean size units, e.g. 8GB")
    })?;
    if marker
        .metadata()
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age.as_secs() < policy.cleanup_interval_seconds)
        && inventory::physical_size(&base(root))? <= max_size
    {
        return Ok(());
    }
    let max_age = crate::config::parse_cache_age(&policy.older_than)
        .ok_or_else(|| io::Error::other("cache.older_than: use days, e.g. 7d"))?;
    maintain_hints(&base(root), policy, 0)?;
    views::prune(root, &base(root), policy, true)?;
    let mut count = 0;
    let mut candidates = Vec::new();
    for dir in entries(&objects, &mut count)? {
        if !dir
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(valid_id)
        {
            continue;
        }
        let meta = match fs::metadata(dir.join(SNAPSHOT_FILE)) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // A terminated writer can leave a temporary object directory.
                // The store lock excludes a writer; an extant reader lease
                // still wins if external damage removed the payload file.
                let file = OpenOptions::new()
                    .create(true)
                    .truncate(false)
                    .read(true)
                    .write(true)
                    .open(dir.join("lease"))?;
                if FileExt::try_lock_exclusive(&file)? {
                    fs::remove_dir_all(dir)?;
                }
                continue;
            }
            Err(error) => return Err(error),
        };
        let used = fs::metadata(dir.join("used"))
            .and_then(|m| m.modified())
            .or_else(|_| meta.modified())?;
        candidates.push((used, meta.len(), dir));
    }
    // Fully enumerate all owned views before deleting any object. A bounded
    // inventory error leaves the whole store intact. Buckets are directories;
    // a stray file such as Finder's `.DS_Store` owns no view.
    let mut views = Vec::new();
    let buckets = entries(&base(root).join("projects"), &mut count)?;
    for bucket in buckets.into_iter().filter(|p| p.is_dir()) {
        for (dir, view) in bucket_views(&bucket, &mut count)? {
            views.push((dir, view.object));
        }
    }
    let local = project_cache_dir(root);
    if local == base(root) {
        for (dir, view) in bucket_views(&local, &mut count)? {
            views.push((dir, view.object));
        }
    }
    let mut total = inventory::physical_size(&base(root))?;
    candidates.sort_by_key(|(used, _, _)| *used);
    for (used, _size, dir) in candidates {
        let age = used.elapsed().unwrap_or_default().as_secs();
        if total <= max_size && (age < policy.idle_grace_seconds || age < max_age) {
            continue;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(dir.join("lease"))?;
        if !FileExt::try_lock_exclusive(&file)? {
            continue;
        }
        let id = dir
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| io::Error::other("object id"))?;
        for (view_dir, object) in &views {
            if object != id {
                continue;
            }
            // Flat buckets and views with a newer reuse fence may have
            // files outside this generation's publication.
            if view_dir == &local
                || view_dir.parent() == Some(base(root).join("projects").as_path())
                || entries(view_dir, &mut count)?.iter().any(|entry| {
                    entry
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(crate::snapshot_db::is_newer_reuse_fence)
                })
            {
                for name in [SNAPSHOT_FILE, VIEW] {
                    let _ = fs::remove_file(view_dir.join(name));
                }
            } else {
                fs::remove_dir_all(view_dir)?;
            }
        }
        fs::remove_dir_all(&dir)?;
        total = inventory::physical_size(&base(root))?;
    }
    legacy::clean(root, &base(root), policy, total)?;
    write_atomic(&marker, b"")
}

#[cfg(test)]
mod tests {
    use super::super::test_env::isolated_cache;
    use super::*;

    fn fixture() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("fixture");
        git2::Repository::init(dir.path()).expect("repository");
        fs::write(dir.path().join("entry.ts"), "export const complete = 1;\n").expect("source");
        dir
    }

    fn snapshot(root: &Path, content: &str) -> Snapshot {
        let mut s = Snapshot::new(vec![root.to_string_lossy().into_owned()]);
        let mut file = FileAnalysis::new("entry.ts".into());
        file.mtime = 123;
        file.loc = content.lines().count();
        s.files.push(file);
        s
    }

    #[cfg(unix)]
    #[test]
    fn one_payload_across_roots_provenance_and_aliases() {
        let _legacy_json = crate::snapshot::test_env::legacy_json_publication();
        use std::os::unix::fs::MetadataExt;
        let (_cache, _guard) = isolated_cache();
        let a = fixture();
        let b = fixture();
        let s = snapshot(a.path(), "first");
        s.save(a.path()).expect("save first");
        let mut t = snapshot(b.path(), "first");
        t.metadata.generated_at = "another timestamp".into();
        t.files[0].mtime = 456;
        t.save(b.path()).expect("save second");
        let ap = Snapshot::snapshot_path(a.path());
        let bp = Snapshot::snapshot_path(b.path());
        assert_eq!(
            fs::metadata(&ap).expect("a").ino(),
            fs::metadata(&bp).expect("b").ino()
        );
        let loaded = Snapshot::load(b.path()).expect("bound load");
        assert_eq!(loaded.metadata.roots, t.metadata.roots);
        assert_eq!(loaded.metadata.generated_at, "another timestamp");
        assert_eq!(loaded.files[0].mtime, 456);
    }

    #[test]
    fn active_cloned_baseline_survives_zero_budget_then_retires() {
        let _legacy_json = crate::snapshot::test_env::legacy_json_publication();
        let (_cache, _guard) = isolated_cache();
        let project = fixture();
        let mut s = snapshot(project.path(), "first");
        s.save(project.path()).expect("publish");
        let baseline = s.clone();
        let dir = entries(&base(project.path()).join("objects"), &mut 0)
            .expect("objects")
            .into_iter()
            .find(|p| p.is_dir())
            .expect("object");
        s.files[0].loc += 1;
        s.save(project.path()).expect("new current generation");
        let policy = crate::config::CacheConfig {
            max_size: "0".into(),
            older_than: "0d".into(),
            cleanup_interval_seconds: 0,
            idle_grace_seconds: 0,
            ..Default::default()
        };
        drop(s);
        {
            let _lock = store_lock(project.path()).expect("lock");
            auto_clean_locked(project.path(), &policy).expect("active cleanup");
        }
        assert!(
            dir.join(SNAPSHOT_FILE).exists(),
            "cloned baseline owns disk payload"
        );
        drop(baseline);
        {
            let _lock = store_lock(project.path()).expect("lock");
            auto_clean_locked(project.path(), &policy).expect("idle cleanup");
        }
        assert!(!dir.exists(), "unheld idle object retired");
        assert!(
            !Snapshot::snapshot_path(project.path()).exists(),
            "idle current aliases retired too"
        );
    }

    #[test]
    fn input_fence_separates_dirty_added_deleted_config_and_scope() {
        let (_cache, _guard) = isolated_cache();
        let project = fixture();
        let original = input_key(project.path(), project.path()).expect("key");
        fs::write(
            project.path().join("entry.ts"),
            "export const changed = 2;\n",
        )
        .expect("dirty");
        assert_ne!(
            original,
            input_key(project.path(), project.path()).expect("dirty key")
        );
        fs::write(
            project.path().join("entry.ts"),
            "export const complete = 1;\n",
        )
        .expect("restore");
        fs::write(project.path().join("new.ts"), "export const added = 3;\n").expect("added");
        assert_ne!(
            original,
            input_key(project.path(), project.path()).expect("added key")
        );
        fs::remove_file(project.path().join("new.ts")).expect("delete");
        assert_eq!(
            original,
            input_key(project.path(), project.path()).expect("restored key")
        );
        fs::create_dir(project.path().join(".loctree")).expect("config dir");
        fs::write(
            project.path().join(".loctree/config.toml"),
            "[cache]\nmax_size='1GB'\n",
        )
        .expect("retention");
        let retention = input_key(project.path(), project.path()).expect("retention key");
        fs::write(
            project.path().join(".loctree/config.toml"),
            "[cache]\nmax_size='2GB'\n",
        )
        .expect("retention change");
        assert_eq!(
            retention,
            input_key(project.path(), project.path()).expect("retention key")
        );
        fs::write(
            project.path().join(".loctree/config.toml"),
            "[analyzer]\nparser='ts'\n",
        )
        .expect("analysis config");
        assert_ne!(
            retention,
            input_key(project.path(), project.path()).expect("config key")
        );
    }

    #[test]
    fn republishing_without_a_scan_key_prevents_rebind() {
        let (_cache, _guard) = isolated_cache();
        let project = fixture();
        let root = project.path();
        commit_all(root, "initial");
        acquire_snapshot(
            &[root.to_path_buf()],
            SnapshotReusePolicy::Strict,
            &AcquireOptions::default(),
        )
        .unwrap();
        assert_eq!(
            crate::snapshot_db::stored_input_key(root).unwrap(),
            Some(input_key(root, root).unwrap())
        );
        // Import and other ordinary saves have no proof of the scan inputs.
        snapshot(root, "foreign").save(root).unwrap();
        assert_eq!(crate::snapshot_db::stored_input_key(root).unwrap(), None);
        assert!(
            reuse_input(root, root, &lock_snapshot_acquisition(root).unwrap())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn shared_worktree_acquisition_reuses_complete_payload_and_rebinds_root() {
        let _legacy_json = crate::snapshot::test_env::legacy_json_publication();
        let (_cache, _guard) = isolated_cache();
        let project = fixture();
        let repo = git2::Repository::open(project.path()).expect("repo");
        let mut index = repo.index().expect("index");
        index.add_path(Path::new("entry.ts")).expect("add");
        let tree = repo
            .find_tree(index.write_tree().expect("tree"))
            .expect("tree object");
        let signature = git2::Signature::now("test", "test@example.invalid").expect("signature");
        repo.commit(Some("HEAD"), &signature, &signature, "fixture", &tree, &[])
            .expect("commit");
        let other = tempfile::tempdir().expect("worktree parent");
        let worktree = other.path().join("checkout");
        repo.worktree("parallel", &worktree, None)
            .expect("worktree");
        let s = snapshot(project.path(), "full");
        let key = input_key(project.path(), project.path()).expect("key");
        s.save_with_input_key(project.path(), Some(&key))
            .expect("save");
        let shared = reuse_input(
            &worktree,
            &worktree,
            &lock_snapshot_acquisition(&worktree).unwrap(),
        )
        .expect("lookup")
        .expect("reused");
        assert_eq!(
            shared.metadata.roots,
            vec![worktree.to_string_lossy().into_owned()]
        );
        assert_eq!(shared.files.len(), 1);
        fs::write(worktree.join("entry.ts"), "export const changed=9;").expect("dirty checkout");
        assert!(
            reuse_input(
                &worktree,
                &worktree,
                &lock_snapshot_acquisition(&worktree).unwrap()
            )
            .expect("dirty lookup")
            .is_none()
        );
    }

    #[test]
    fn view_mismatch_fails_closed_and_read_only_does_not_write() {
        let _legacy_json = crate::snapshot::test_env::legacy_json_publication();
        let (_cache, _guard) = isolated_cache();
        let project = fixture();
        let s = snapshot(project.path(), "full");
        s.save(project.path()).expect("save");
        let path = Snapshot::snapshot_path(project.path());
        let object = s.cache_lease.object_id().expect("id").expect("published");
        let used = object_dir(project.path(), &object)
            .expect("dir")
            .join("used");
        let before = used.metadata().expect("marker").modified().expect("mtime");
        let loaded = Snapshot::load_with_options(project.path(), false, true).expect("read-only");
        assert_eq!(
            before,
            used.metadata().expect("marker").modified().expect("mtime")
        );
        drop(loaded);
        let mut view = read_view(&path.with_file_name(VIEW))
            .expect("view")
            .expect("binding");
        view.payload_sha256 = "wrong-generation".into();
        write_atomic(
            &path.with_file_name(VIEW),
            serde_json::to_vec(&view).expect("json"),
        )
        .expect("replace view");
        assert_eq!(
            Snapshot::load(project.path())
                .expect_err("corrupt binding refused")
                .kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn custom_scan_cannot_seed_default_shared_lookup() {
        let (_cache, _guard) = isolated_cache();
        let project = fixture();
        let mut parsed = unified_scan_args(project.path(), false);
        assert!(default_scan_key(project.path(), &[project.path().into()], &parsed).is_some());
        parsed.extensions = Some(HashSet::from(["rs".into()]));
        assert!(default_scan_key(project.path(), &[project.path().into()], &parsed).is_none());
    }

    #[test]
    fn project_binding_does_not_duplicate_scoped_root_suffix() {
        let (_cache, _guard) = isolated_cache();
        let a = fixture();
        let b = fixture();
        fs::create_dir(a.path().join("src")).expect("scope a");
        fs::create_dir(b.path().join("src")).expect("scope b");
        let make = |root: &Path| {
            let mut s = snapshot(root, "full");
            s.metadata.roots = vec![root.join("src").to_string_lossy().into_owned()];
            s.metadata.resolver_config = Some(ResolverConfig {
                py_roots: s.metadata.roots.clone(),
                ts_paths: HashMap::new(),
                ts_base_url: None,
                rust_crate_roots: vec![],
            });
            s
        };
        let source = make(a.path());
        source.save(a.path()).expect("source");
        let target = make(b.path());
        target.save(b.path()).expect("target");
        let loaded = Snapshot::load(b.path()).expect("load");
        assert_eq!(loaded.metadata.roots, target.metadata.roots);
        assert_eq!(
            loaded.metadata.resolver_config.expect("config").py_roots,
            target.metadata.roots
        );
    }

    #[test]
    fn external_tsconfig_bytes_are_part_of_shared_identity() {
        let (_cache, _guard) = isolated_cache();
        let project = fixture();
        let parent = tempfile::tempdir().expect("external config");
        let config = parent.path().join("base.json");
        fs::write(&config, "{compilerOptions:{baseUrl:'one'}}").expect("base");
        fs::write(
            project.path().join("tsconfig.json"),
            serde_json::json!({"extends":config}).to_string(),
        )
        .expect("extends");
        let first = input_key(project.path(), project.path()).expect("first");
        fs::write(config, "{compilerOptions:{baseUrl:'two'}}").expect("change parent");
        assert_ne!(
            first,
            input_key(project.path(), project.path()).expect("changed key")
        );
    }

    #[test]
    fn relative_cache_lock_is_addressed_from_project_not_process_cwd() {
        let (_cache, _guard) = isolated_cache();
        let project = fixture();
        let _relative =
            super::super::test_env::EnvVarGuard::set_str(LOCT_CACHE_DIR_ENV, ".loctree");
        assert_eq!(
            project_cache_lock_path(project.path()),
            project_cache_dir(project.path()).join("locks/.loctree.v15.lock")
        );
    }

    #[test]
    fn captured_fence_never_certifies_bytes_read_after_the_capture() {
        let (_cache, _guard) = isolated_cache();
        let project = fixture();
        let s = snapshot(project.path(), "complete");
        let captured = capture_inputs(project.path(), project.path()).expect("capture A");
        let fence = captured_fence(&s, project.path(), &captured).expect("fence A");
        assert!(fence.starts_with(&format!(
                "[REUSE_FENCE] {}\n",
                s.compute_reuse_fence(project.path())
                    .expect("same protocol")
            )));
        fs::write(project.path().join("entry.ts"), "export const changed = 9;")
            .expect("edit after capture");
        let path = s.reuse_fence_path_for_snapshot(project.path());
        fs::create_dir_all(path.parent().expect("parent")).expect("cache");
        write_atomic(&path, fence).expect("write captured fence");
        assert!(
            !s.reuse_fence_matches(project.path()).expect("drift"),
            "A facts cannot certify B bytes"
        );
    }

    #[test]
    fn size_pressure_bypasses_the_periodic_interval_and_idle_grace() {
        let (_cache, _guard) = isolated_cache();
        let project = fixture();
        let s = snapshot(project.path(), "full");
        s.save(project.path()).expect("publish");
        drop(s);
        let policy = crate::config::CacheConfig {
            max_size: "0".into(),
            cleanup_interval_seconds: 3600,
            idle_grace_seconds: 3600,
            ..Default::default()
        };
        let _project = acquire_snapshot_cache_lock(project.path()).expect("project lock");
        let _store = store_lock(project.path()).expect("store lock");
        auto_clean_locked(project.path(), &policy).expect("pressure cleanup");
        assert!(!Snapshot::snapshot_path(project.path()).exists());
    }

    #[test]
    fn interrupted_object_publication_cannot_block_future_cleanup() {
        let (_cache, _guard) = isolated_cache();
        let project = fixture();
        let _project = acquire_snapshot_cache_lock(project.path()).expect("project lock");
        let _store = store_lock(project.path()).expect("store lock");
        let dir = object_dir(project.path(), &"0".repeat(64)).expect("object");
        fs::create_dir_all(&dir).expect("partial directory");
        fs::write(dir.join("loctree_tmp_interrupted"), "partial payload").expect("partial bytes");
        let reader = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(dir.join("lease"))
            .expect("lease");
        FileExt::lock_shared(&reader).expect("in-flight owner");
        let policy = crate::config::CacheConfig {
            max_size: "0".into(),
            ..Default::default()
        };
        auto_clean_locked(project.path(), &policy).expect("protected incomplete object");
        assert!(dir.exists());
        drop(reader);
        auto_clean_locked(project.path(), &policy).expect("orphan cleanup");
        assert!(!dir.exists());
    }

    #[test]
    fn stray_files_beside_buckets_do_not_disable_cleanup() {
        let (_cache, _guard) = isolated_cache();
        let project = fixture();
        let s = snapshot(project.path(), "full");
        s.save(project.path()).expect("publish");
        drop(s);
        let namespace = base(project.path());
        fs::write(namespace.join(".DS_Store"), "finder").expect("root metadata");
        fs::write(namespace.join("projects").join(".DS_Store"), "finder")
            .expect("projects metadata");
        let policy = crate::config::CacheConfig {
            max_size: "0".into(),
            ..Default::default()
        };
        {
            let _project = acquire_snapshot_cache_lock(project.path()).expect("project lock");
            let _store = store_lock(project.path()).expect("store lock");
            auto_clean_locked(project.path(), &policy).expect("cleanup beside Finder metadata");
        }
        assert!(!Snapshot::snapshot_path(project.path()).exists());
        sweep_orphan_objects(&namespace).expect("sweep past a stray file beside project buckets");
    }

    fn commit_all(root: &Path, message: &str) {
        let repo = git2::Repository::open(root).expect("repo");
        let mut index = repo.index().expect("index");
        index
            .add_all(["*.ts"], git2::IndexAddOption::DEFAULT, None)
            .expect("add sources");
        index.write().expect("index write");
        let tree = repo
            .find_tree(index.write_tree().expect("tree"))
            .expect("tree object");
        let signature = git2::Signature::now("test", "test@example.invalid").expect("signature");
        let parent = repo.head().ok().and_then(|head| head.peel_to_commit().ok());
        let parents: Vec<_> = parent.iter().collect();
        repo.commit(
            Some("HEAD"),
            &signature,
            &signature,
            message,
            &tree,
            &parents,
        )
        .expect("commit");
    }

    #[test]
    fn changed_head_selects_new_view_but_new_source_requires_new_facts() {
        let _legacy_json = crate::snapshot::test_env::legacy_json_publication();
        let (_cache, _guard) = isolated_cache();
        let project = fixture();
        commit_all(project.path(), "initial");
        let roots = vec![project.path().to_path_buf()];
        let options = AcquireOptions {
            quiet: true,
            ..Default::default()
        };
        let first =
            acquire_snapshot_with_provenance(&roots, SnapshotReusePolicy::ReuseFence, &options)
                .expect("initial scan");
        let id = first.snapshot.cache_lease.object_id().expect("first id");
        commit_all(project.path(), "same inputs");
        let same =
            acquire_snapshot_with_provenance(&roots, SnapshotReusePolicy::ReuseFence, &options)
                .expect("reuse with new HEAD");
        assert_eq!(same.provenance, AcquisitionProvenance::Cached);
        assert_eq!(same.snapshot.cache_lease.object_id().expect("same id"), id);
        assert_eq!(
            same.snapshot.metadata.git_commit,
            Snapshot::git_context_for(project.path()).commit
        );
        fs::write(
            project.path().join("new.ts"),
            "export const genuinely_new = 2;",
        )
        .expect("new source");
        commit_all(project.path(), "new universe");
        let changed =
            acquire_snapshot_with_provenance(&roots, SnapshotReusePolicy::ReuseFence, &options)
                .expect("new source scan");
        assert_eq!(changed.provenance, AcquisitionProvenance::Rebuilt);
        assert!(
            changed
                .snapshot
                .files
                .iter()
                .any(|file| file.path == "new.ts")
        );
        assert_ne!(
            changed
                .snapshot
                .cache_lease
                .object_id()
                .expect("changed id"),
            id
        );
    }
    #[test]
    fn handoff_baton_preserves_a_generation_after_the_builder_graph_drops() {
        let _legacy_json = crate::snapshot::test_env::legacy_json_publication();
        let (_cache, _guard) = isolated_cache();
        let project = fixture();
        let built = snapshot(project.path(), "full");
        built.save(project.path()).expect("publish");
        let handoff = built.cache_lease.clone();
        drop(built);
        let policy = crate::config::CacheConfig {
            max_size: "0".into(),
            idle_grace_seconds: 0,
            cleanup_interval_seconds: 0,
            ..Default::default()
        };
        {
            let _project = acquire_snapshot_cache_lock(project.path()).expect("project");
            let _store = store_lock(project.path()).expect("store");
            auto_clean_locked(project.path(), &policy).expect("concurrent pressure");
        }
        let loaded =
            Snapshot::load(project.path()).expect("consumer receives protected generation");
        assert_eq!(loaded.files.len(), 1);
        drop(handoff);
        assert!(Snapshot::snapshot_path(project.path()).exists());
        drop(loaded);
        {
            let _project = acquire_snapshot_cache_lock(project.path()).expect("project");
            let _store = store_lock(project.path()).expect("store");
            auto_clean_locked(project.path(), &policy).expect("released generation");
        }
        assert!(!Snapshot::snapshot_path(project.path()).exists());
    }

    #[test]
    fn authored_absolute_import_does_not_redirect_into_another_checkout() {
        let (_cache, _guard) = isolated_cache();
        let project = fixture();
        let target = project.path().join("dependency.ts");
        fs::write(&target, "export const dependency = 1;").expect("dependency");
        fs::write(
            project.path().join("entry.ts"),
            format!(
                "import {}; export const complete = 1;",
                serde_json::to_string(&target).expect("specifier")
            ),
        )
        .expect("absolute import");
        commit_all(project.path(), "absolute source input");
        let other = tempfile::tempdir().expect("worktree parent");
        let checkout = other.path().join("checkout");
        git2::Repository::open(project.path())
            .expect("repo")
            .worktree("literal-checkout", &checkout, None)
            .expect("worktree");
        let source = acquire_snapshot(
            &[project.path().to_path_buf()],
            SnapshotReusePolicy::Strict,
            &AcquireOptions {
                quiet: true,
                ..Default::default()
            },
        )
        .expect("source analysis");
        assert!(!snapshot_inputs_portable(&source));
        assert_eq!(
            input_key(project.path(), project.path()).expect("source key"),
            input_key(&checkout, &checkout).expect("same text key")
        );
        assert!(
            reuse_input(
                &checkout,
                &checkout,
                &lock_snapshot_acquisition(&checkout).unwrap()
            )
            .expect("portable guard")
            .is_none()
        );
        assert!(
            !Snapshot::snapshot_path(&checkout).exists(),
            "no invented checkout-local target is published"
        );
    }
}
