//! A bounded handoff for query scans under the existing checkout writer lock.
//! The mailbox has no role in ordinary snapshot loading or cache inspection.
use super::*;
use std::io::{BufRead, BufReader, BufWriter, Read};

#[derive(Serialize, Deserialize)]
struct ScanState {
    started: String,
    ready: Option<ScanReply>,
}

#[derive(Clone, Serialize, Deserialize)]
struct ScanReply {
    id: String,
    scope: Vec<String>,
    storage: ReplyStorage,
    environment: String,
    #[serde(default)]
    full_scan: bool,
}

impl ScanReply {
    fn matches_settings(&self, environment: &str, full_scan: bool) -> bool {
        self.environment == environment && (!full_scan || self.full_scan)
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
enum ReplyStorage {
    Checkout,
    File { unstable: bool },
}

struct Mailbox {
    dir: PathBuf,
}

impl Mailbox {
    fn new(root: &Path) -> Self {
        Self {
            dir: project_cache_dir(root),
        }
    }

    fn state(&self) -> io::Result<Option<ScanState>> {
        let path = self.dir.join("query-scan-v1.state");
        match self.open(&path) {
            Ok(file) => serde_json::from_reader(BufReader::new(file).take(1024 * 1024))
                .map(Some)
                .map_err(io::Error::other),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn answer_path(&self) -> PathBuf {
        self.dir.join("query-scan-v1.answer")
    }

    fn open(&self, path: &Path) -> io::Result<File> {
        if !fs::symlink_metadata(path)?.is_file() {
            return Err(io::Error::other("query scan mailbox is not a regular file"));
        }
        let path = crate::fs_utils::SanitizedPath::within(&self.dir, path)?;
        File::open(path.as_path())
    }

    // Only the checkout writer uses this staging file. A crashed writer can
    // leave one partial file, which the next writer replaces.
    fn replace(
        &self,
        root: &Path,
        destination: &Path,
        write: impl FnOnce(&mut BufWriter<File>) -> io::Result<()>,
    ) -> io::Result<()> {
        validate_cache_path_for_root(root, destination)?;
        fs::create_dir_all(&self.dir)?;
        let stage = self.dir.join("query-scan-v1.stage");
        match fs::remove_file(&stage) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let mut open = File::options();
        open.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            open.mode(0o600);
        }
        let mut out = BufWriter::new(open.open(&stage)?);
        write(&mut out)?;
        out.flush()?;
        drop(out);
        fs::rename(stage, destination)
    }

    fn write_state(&self, root: &Path, state: &ScanState) -> io::Result<()> {
        self.replace(root, &self.dir.join("query-scan-v1.state"), |out| {
            serde_json::to_writer(out, state).map_err(io::Error::other)
        })
    }
}

/// Observe a checkout before waiting for a scan. The two observed identities
/// exclude both the scan already reading and an earlier completed reply.
pub struct QueryScanRequest {
    mailbox: Mailbox,
    observed: io::Result<Option<ScanState>>,
}

impl QueryScanRequest {
    pub fn observe(root: &Path) -> Self {
        let mailbox = Mailbox::new(root);
        let observed =
            validate_cache_path_for_root(root, &mailbox.dir).and_then(|()| mailbox.state());
        Self { mailbox, observed }
    }

    fn accepts_id(&self, id: &str) -> bool {
        self.observed.as_ref().is_ok_and(|observed| {
            observed.as_ref().is_none_or(|state| {
                state.started != id && state.ready.as_ref().is_none_or(|ready| ready.id != id)
            })
        })
    }

    /// The in-memory result of a scan uses the same eligibility rule as a
    /// result opened by another process.
    pub fn accepts(&self, snapshot: &Snapshot, environment: &str, full_scan: bool) -> bool {
        snapshot
            .cache_lease
            .query_scan_id
            .as_deref()
            .is_some_and(|id| {
                self.accepts_id(id)
                    && self
                        .mailbox
                        .state()
                        .ok()
                        .flatten()
                        .and_then(|state| state.ready)
                        .is_some_and(|reply| {
                            reply.id == id && reply.matches_settings(environment, full_scan)
                        })
            })
    }

    fn ready(
        &self,
        scope: &[String],
        skipped: &[String],
        environment: &str,
        full_scan: bool,
    ) -> Option<ScanReply> {
        let reply = self.mailbox.state().ok()??.ready?;
        (self.accepts_id(&reply.id)
            && reply.scope == scope
            && !skipped.contains(&reply.id)
            && reply.matches_settings(environment, full_scan))
        .then_some(reply)
    }

    fn load(&self, root: &Path, reply: &ScanReply) -> io::Result<Option<Snapshot>> {
        let snapshot = match reply.storage {
            ReplyStorage::Checkout => {
                let activity = acquire_checkout_activity(root, true)?;
                let Some((mut graph, _)) = Snapshot::load_from_checkout_store(root, false)? else {
                    return Ok(None);
                };
                if graph.cache_lease.query_scan_id.as_deref() != Some(reply.id.as_str()) {
                    return Ok(None);
                }
                graph.cache_lease.set_activity(activity);
                graph
            }
            ReplyStorage::File { unstable } => {
                let mut file = BufReader::new(self.mailbox.open(&self.mailbox.answer_path())?);
                let mut id = String::new();
                (&mut file).take(64).read_line(&mut id)?;
                if id.strip_suffix('\n') != Some(reply.id.as_str()) {
                    return Ok(None);
                }
                let mut graph: Snapshot =
                    serde_json::from_reader(file).map_err(io::Error::other)?;
                graph.cache_lease.query_scan_id = Some(reply.id.clone());
                graph.cache_lease.scan_inputs_changed = unstable;
                graph
            }
        };
        let scope =
            normalize_roots_for_scope_compare(snapshot.metadata.roots.iter().map(Path::new), root);
        Ok((scope == reply.scope && snapshot.analysis_is_compatible()).then_some(snapshot))
    }
}

pub(super) struct QueryScan {
    mailbox: Mailbox,
    state: ScanState,
    environment: String,
    full_scan: bool,
}

impl QueryScan {
    pub(super) fn begin(root: &Path, scope: &Path) -> io::Result<Self> {
        let mailbox = Mailbox::new(root);
        let state = ScanState {
            started: uuid::Uuid::new_v4().to_string(),
            ready: mailbox.state().ok().flatten().and_then(|state| state.ready),
        };
        mailbox.write_state(root, &state)?;
        Ok(Self {
            mailbox,
            state,
            environment: store::query_environment(scope, false),
            full_scan: false,
        })
    }

    pub(super) fn configure(&mut self, scope: &Path, parsed: &ParsedArgs) {
        if parsed.force_non_git {
            self.environment = store::query_environment(scope, true);
        }
        self.full_scan = parsed.full_scan;
    }

    pub(super) fn id(&self) -> &str {
        &self.state.started
    }

    pub(super) fn finish(mut self, root: &Path, snapshot: &Snapshot) -> io::Result<()> {
        // If the cache was removed during the scan, a new request could not see
        // the announcement and would take this graph for a later one.
        let announced = self.mailbox.state()?;
        if announced.is_none_or(|state| state.started != self.state.started) {
            return Ok(());
        }
        let unstable = snapshot.scan_warning().is_some();
        let storage = if snapshot.committed_generation().is_some() && !unstable {
            ReplyStorage::Checkout
        } else {
            // The first line binds this file to its ready record even if a
            // later writer replaces the file as a waiter opens it.
            self.mailbox
                .replace(root, &self.mailbox.answer_path(), |out| {
                    writeln!(out, "{}", self.id())?;
                    serde_json::to_writer(out, snapshot).map_err(io::Error::other)
                })?;
            ReplyStorage::File { unstable }
        };
        self.state.ready = Some(ScanReply {
            id: self.state.started.clone(),
            scope: normalize_roots_for_scope_compare(
                snapshot.metadata.roots.iter().map(Path::new),
                root,
            ),
            storage,
            environment: self.environment,
            full_scan: self.full_scan,
        });
        self.mailbox.write_state(root, &self.state)?;
        if matches!(storage, ReplyStorage::Checkout) {
            let _ = fs::remove_file(self.mailbox.answer_path());
        }
        Ok(())
    }
}

pub(crate) enum QueryTurn<T> {
    Answer(Box<Snapshot>),
    Writer(SnapshotCacheLock, T),
}

/// A waiter can take a finished reply without queueing to hydrate the graph
/// under the writer lock. The same lock deadline covers both outcomes.
pub(crate) fn wait_for_query<T>(
    root: &Path,
    roots: &[PathBuf],
    request: &QueryScanRequest,
    force_non_git: bool,
    full_scan: bool,
    mut admit: impl FnMut() -> io::Result<T>,
) -> io::Result<QueryTurn<T>> {
    if request.mailbox.dir != project_cache_dir(root) {
        return Ok(QueryTurn::Writer(
            lock_snapshot_acquisition(root)?,
            admit()?,
        ));
    }
    let scope = normalize_requested_roots_for_scope_compare(roots);
    let scan_roots = canonical_roots_for_scan_metadata(roots);
    let environment = store::query_environment(
        scan_roots.first().map_or(root, PathBuf::as_path),
        force_non_git,
    );
    let lock_path = project_cache_lock_path(root);
    validate_cache_path_for_root(root, &lock_path)?;
    let file = open_snapshot_cache_lock_file(&lock_path)?;
    let mut skipped = Vec::new();
    loop {
        let ready = || request.ready(&scope, &skipped, &environment, full_scan);
        let reply = match lock_file_or(&file, &lock_path, false, LockRole::Acquisition, &ready)? {
            Some(reply) => reply,
            None => {
                // A reply can land between the probe and the successful lock.
                if let Some(reply) = ready() {
                    FileExt::unlock(&file)?;
                    reply
                } else {
                    record_lock_owner(&file);
                    let lock = SnapshotCacheLock {
                        file,
                        cleaning: false,
                    };
                    return Ok(QueryTurn::Writer(lock, admit()?));
                }
            }
        };
        let _permit = admit()?;
        if let Ok(Some(snapshot)) = request.load(root, &reply) {
            return Ok(QueryTurn::Answer(Box::new(snapshot)));
        }
        skipped.push(reply.id);
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_env::EnvVarGuard;
    use super::*;

    /// A request that arrives after the cache was removed sees no scan at all.
    /// The running scan read its files before the request, so it stays silent.
    #[test]
    #[serial_test::serial]
    fn a_scan_whose_announcement_was_removed_is_not_shared() {
        let temp = tempfile::TempDir::new().unwrap();
        let _cache = EnvVarGuard::set_path("LOCT_CACHE_DIR", &temp.path().join("cache"));
        let root = temp.path().join("project");
        fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let graph = Snapshot::new(vec![root.display().to_string()]);
        let ready = |request: &QueryScanRequest| {
            let state = request.mailbox.state().unwrap();
            state
                .and_then(|state| state.ready)
                .is_some_and(|reply| request.accepts_id(&reply.id))
        };

        let before = QueryScanRequest::observe(&root);
        let scan = QueryScan::begin(&root, &root).unwrap();
        scan.finish(&root, &graph).unwrap();
        assert!(ready(&before), "a later scan answers a waiting request");

        let scan = QueryScan::begin(&root, &root).unwrap();
        fs::remove_dir_all(&before.mailbox.dir).unwrap();
        let after = QueryScanRequest::observe(&root);
        scan.finish(&root, &graph).unwrap();
        assert!(!ready(&after), "this scan started before the request");
    }

    /// `--fresh` asks for a full scan, and other settings can give another graph.
    #[test]
    #[serial_test::serial]
    fn a_shared_scan_has_the_mode_and_settings_of_the_request() {
        let temp = tempfile::TempDir::new().unwrap();
        let _cache = EnvVarGuard::set_path("LOCT_CACHE_DIR", &temp.path().join("cache"));
        let root = temp.path().join("project");
        fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let graph = Snapshot::new(vec![root.display().to_string()]);
        let scope = normalize_requested_roots_for_scope_compare(std::slice::from_ref(&root));
        let answers = |full_scan: bool, force_non_git: bool| {
            let request = QueryScanRequest::observe(&root);
            let mut scan = QueryScan::begin(&root, &root).unwrap();
            let parsed = ParsedArgs {
                full_scan,
                force_non_git,
                ..Default::default()
            };
            scan.configure(&root, &parsed);
            scan.finish(&root, &graph).unwrap();
            let (root, scope) = (root.clone(), scope.clone());
            move |full: bool, non_git: bool| {
                let environment = store::query_environment(&root, non_git);
                request.ready(&scope, &[], &environment, full).is_some()
            }
        };
        let incremental = answers(false, false);
        assert!(incremental(false, false));
        assert!(!incremental(true, false), "--fresh needs a full scan");
        assert!(!incremental(false, true), "other Git handling");
        {
            let _json = EnvVarGuard::set_path("LOCT_SNAPSHOT_JSON", Path::new("1"));
            assert!(!incremental(false, false), "other publication format");
        }
        let full = answers(true, false);
        assert!(full(true, false) && full(false, false));
    }
}
