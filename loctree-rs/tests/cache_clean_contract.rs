//! Contract of `loct cache clean`: keep current indexes, remove what an older
//! version left behind, and never block other `loct` commands.
//!
//! Every test runs the real `loct` program on small Git repositories with its
//! own `LOCT_CACHE_DIR`. The file is Unix-only and needs a C compiler, which
//! the bundled SQLite needs as well.
//!
//! How an overlap is pinned: a small library is loaded into the cleaning
//! process and wraps `opendir`, because no bucket can be measured or removed
//! without opening its directory. At the chosen moment it reports the bucket
//! and stops the process. The test waits for the stopped state, so neither
//! timing nor the internals of cleaning decide the outcome.
#![cfg(unix)]

use assert_cmd::cargo::cargo_bin;
use fs4::fs_std::FileExt;
use loctree::snapshot_db::SNAPSHOT_DB_FILE;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime};
use tempfile::TempDir;

const RETIRED_DB: &str = "snapshot.db";
const RETIRED_SUFFIXES: [&str; 6] = ["", "-wal", "-shm", "-journal", ".invalid", ".corrupt"];
const DAY: u64 = 86_400;
/// Upper bound for a hung child. It never decides whether a test passes.
const DEADLINE: Duration = Duration::from_secs(60);

// --- fixture ---------------------------------------------------------------

struct Lab {
    dir: TempDir,
}

struct Repo {
    root: PathBuf,
    id: String,
    bucket: PathBuf,
}

impl Repo {
    fn db(&self) -> PathBuf {
        self.bucket.join(SNAPSHOT_DB_FILE)
    }

    fn retired(&self) -> PathBuf {
        self.bucket.join(RETIRED_DB)
    }

    fn db_len(&self) -> u64 {
        fs::metadata(self.db()).expect("current store").len()
    }
}

struct Ran {
    ok: bool,
    code: Option<i32>,
    text: String,
}

impl From<Output> for Ran {
    fn from(output: Output) -> Self {
        Self {
            ok: output.status.success(),
            code: output.status.code(),
            text: format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            ),
        }
    }
}

impl Ran {
    /// One line names `subject` and gives one of the `causes` for it. Paths
    /// do not count, because they contain words such as "cache" and "lock".
    fn names(&self, subject: &str, causes: &[&str]) -> bool {
        self.text.lines().any(|line| {
            let line = line.to_lowercase();
            let words: Vec<&str> = line.split_whitespace().collect();
            let plain = words
                .iter()
                .filter(|word| !word.contains("/locks/"))
                .copied()
                .collect::<Vec<_>>()
                .join(" ");
            plain.contains(&subject.to_lowercase())
                && causes.iter().any(|cause| plain.contains(cause))
        })
    }
}

const BUSY: &[&str] = &["held", "lock", "busy", "in use", "active"];

/// The number that the summary puts before `what`, as in "2 current".
fn counted(ran: &Ran, what: &str) -> Option<u64> {
    let words: Vec<&str> = ran.text.split_whitespace().collect();
    words
        .windows(2)
        .filter(|pair| pair[1] == what)
        .find_map(|pair| pair[0].trim_start_matches('(').parse().ok())
}

impl Lab {
    fn new() -> Self {
        let dir = TempDir::new().expect("lab");
        fs::create_dir(dir.path().join("aicx")).unwrap();
        fs::create_dir(dir.path().join("cache")).unwrap();
        Self { dir }
    }

    fn cache(&self) -> PathBuf {
        self.dir.path().join("cache")
    }

    fn loct(&self, cwd: &Path) -> Command {
        let mut command = Command::new(cargo_bin("loct"));
        command
            .current_dir(cwd)
            .env("LOCT_CACHE_DIR", self.cache())
            .env("AICX_HOME", self.dir.path().join("aicx"))
            .env("LOCT_NO_GITIGNORE", "1")
            .env("LOCT_OPEN_BROWSER", "0")
            .env_remove("LOCT_LOCK_TIMEOUT_MS")
            .stdin(Stdio::null());
        command
    }

    fn scan(&self, root: &Path) {
        let ran = Ran::from(self.loct(root).arg("scan").output().unwrap());
        assert!(ran.ok, "scan failed: {}", ran.text);
    }

    /// Create, commit and scan a repository with one source file.
    fn repo(&self, name: &str) -> Repo {
        let root = self.dir.path().join("repos").join(name);
        fs::create_dir_all(root.join("src")).unwrap();
        git(&root, &["init", "-q", "."]);
        write_source(&root, name, 1);
        let known = self.bucket_ids();
        self.scan(&root);
        let mut fresh: Vec<String> = self.bucket_ids().difference(&known).cloned().collect();
        assert_eq!(fresh.len(), 1, "one new checkout for {name}: {fresh:?}");
        let id = fresh.pop().unwrap();
        let bucket = self.cache().join("checkouts").join(&id);
        assert!(bucket.join(SNAPSHOT_DB_FILE).is_file());
        Repo { root, id, bucket }
    }

    fn bucket_ids(&self) -> BTreeSet<String> {
        let Ok(entries) = fs::read_dir(self.cache().join("checkouts")) else {
            return BTreeSet::new();
        };
        entries
            .map(|entry| entry.unwrap())
            .filter(|entry| entry.path().is_dir())
            .map(|entry| entry.file_name().into_string().unwrap())
            .collect()
    }

    /// Leave only checkout stores, so that a size budget depends on nothing
    /// else. Views and seeds are derived data that a scan writes again.
    fn keep_only_checkouts(&self) {
        for name in ["projects", "objects", "blobs"] {
            let path = self.cache().join(name);
            if path.exists() {
                fs::remove_dir_all(path).unwrap();
            }
        }
    }

    /// Bytes that count against `--max-size`.
    fn bytes(&self) -> u64 {
        ["projects", "checkouts", "blobs", "objects"]
            .iter()
            .map(|name| tree_bytes(&self.cache().join(name)))
            .sum()
    }

    fn clean_command(&self, args: &[&str]) -> Command {
        let mut command = self.loct(self.dir.path());
        command.args(["cache", "clean"]).args(args);
        command
    }

    fn clean(&self, args: &[&str]) -> Ran {
        self.clean_command(args).output().unwrap().into()
    }

    fn seed_db(&self) -> PathBuf {
        let mut found: Vec<PathBuf> = fs::read_dir(self.cache().join("blobs"))
            .expect("seed stores")
            .map(|entry| entry.unwrap().path().join("analyses.db"))
            .filter(|path| path.is_file())
            .collect();
        assert_eq!(found.len(), 1, "one seed store: {found:?}");
        found.pop().unwrap()
    }

    /// Number of seed rows for one source path.
    fn seed_rows(&self, rel_path: &str) -> i64 {
        rusqlite::Connection::open(self.seed_db())
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM analyses WHERE rel_path = ?1",
                [rel_path],
                |row| row.get(0),
            )
            .unwrap()
    }
}

fn git(root: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(root)
        .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
        .args(["-c", "commit.gpgsign=false", "-c", "core.hooksPath="])
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
}

/// Write and commit `src/<name>.rs` with the function `<name>_<revision>`.
fn write_source(root: &Path, name: &str, revision: u32) {
    fs::write(
        root.join("src").join(format!("{name}.rs")),
        format!("pub fn {name}_{revision}() -> u32 {{ {revision} }}\n"),
    )
    .unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "change"]);
}

fn tree_bytes(path: &Path) -> u64 {
    if !path.exists() {
        return 0;
    }
    walkdir::WalkDir::new(path)
        .into_iter()
        .map(|entry| entry.unwrap())
        .filter(|entry| entry.file_type().is_file())
        .map(|entry| entry.metadata().unwrap().len())
        .sum()
}

/// Every path below `path` with its length, to prove that nothing changed.
fn listing(path: &Path) -> Vec<(PathBuf, u64)> {
    let mut all: Vec<_> = walkdir::WalkDir::new(path)
        .into_iter()
        .map(|entry| entry.unwrap())
        .map(|entry| (entry.path().to_path_buf(), entry.metadata().unwrap()))
        .map(|(path, meta)| (path, if meta.is_file() { meta.len() } else { 0 }))
        .collect();
    all.sort();
    all
}

fn age(path: &Path, days: u64) {
    File::open(path)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(days * DAY))
        .unwrap();
}

fn put(path: PathBuf, bytes: usize) -> PathBuf {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, vec![0u8; bytes]).unwrap();
    path
}

/// Leave the store of an older version next to the current one: a readable
/// database and the damaged copy that a rebuild sets aside. Returns its size.
fn plant_retired(repo: &Repo, padding: usize) -> u64 {
    fs::copy(repo.db(), repo.retired()).unwrap();
    put(repo.bucket.join("snapshot.db.corrupt"), padding);
    for name in [RETIRED_DB, "snapshot.db.corrupt"] {
        age(&repo.bucket.join(name), 40);
    }
    fs::metadata(repo.retired()).unwrap().len() + padding as u64
}

fn retired_left(repo: &Repo) -> Vec<String> {
    RETIRED_SUFFIXES
        .iter()
        .map(|suffix| format!("{RETIRED_DB}{suffix}"))
        .filter(|name| repo.bucket.join(name).symlink_metadata().is_ok())
        .collect()
}

/// The spelling of sizes in `loct cache` output.
fn human(bytes: u64) -> String {
    let kb = bytes as f64 / 1_000.0;
    if bytes < 1_000 {
        format!("{bytes}B")
    } else if kb < 1_000.0 {
        format!("{kb:.1}KB")
    } else {
        format!("{:.1}MB", kb / 1_000.0)
    }
}

// --- overlap control -------------------------------------------------------

/// Stops the process that loads it, once, inside `opendir` of a checkout
/// bucket. `LOCT_TEST_STOP=second` stops at the second bucket and reports the
/// first one, which has been measured by then. `LOCT_TEST_STOP=locked` stops at
/// a bucket whose lock is held and reports that bucket.
const STOPPER: &str = r#"
#define _GNU_SOURCE
#include <dirent.h>
#include <dlfcn.h>
#include <fcntl.h>
#include <limits.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/file.h>
#include <unistd.h>

static int done;
static char first[PATH_MAX];

static void stop(const char *id) {
    done = 1;
    const char *path = getenv("LOCT_TEST_REPORT");
    char part[PATH_MAX], go[PATH_MAX];
    snprintf(part, sizeof part, "%s.part", path);
    snprintf(go, sizeof go, "%s.go", path);
    FILE *report = fopen(part, "w");
    fputs(id, report);
    fclose(report);
    rename(part, path);
    /* Files, not SIGSTOP: on a busy Mac an early SIGCONT can get lost. */
    while (access(go, F_OK)) usleep(5000);
}

static int is_locked(const char *path, const char *mark, const char *id) {
    char lock[PATH_MAX];
    snprintf(lock, sizeof lock, "%.*s/locks/%s.v15.lock", (int)(mark - path), path, id);
    int fd = open(lock, O_RDONLY);
    if (fd < 0) return 0;
    int held = flock(fd, LOCK_SH | LOCK_NB) != 0;
    close(fd);
    return held;
}

static void visit(const char *path) {
    const char *mode = getenv("LOCT_TEST_STOP");
    const char *mark = path ? strstr(path, "/checkouts/") : NULL;
    if (done || !mode || !mark) return;
    char id[PATH_MAX];
    snprintf(id, sizeof id, "%s", mark + strlen("/checkouts/"));
    id[strcspn(id, "/")] = 0;
    if (!id[0]) return;
    if (!strcmp(mode, "locked")) {
        if (is_locked(path, mark, id)) stop(id);
    } else if (!first[0]) {
        strcpy(first, id);
    } else if (strcmp(first, id)) {
        stop(first);
    }
}

#ifdef __APPLE__
static DIR *wrapped(const char *path) { visit(path); return opendir(path); }
__attribute__((used, section("__DATA,__interpose")))
static struct { const void *new, *old; } table = { (void *)wrapped, (void *)opendir };
#else
DIR *opendir(const char *path) {
    DIR *(*next)(const char *) = (DIR *(*)(const char *))dlsym(RTLD_NEXT, "opendir");
    visit(path);
    return next(path);
}
#endif
"#;

static STOPPER_LIBRARY: LazyLock<(TempDir, PathBuf)> = LazyLock::new(|| {
    let dir = TempDir::new().unwrap();
    let source = dir.path().join("stopper.c");
    let library = dir.path().join("stopper.so");
    fs::write(&source, STOPPER).unwrap();
    let built = Command::new("cc")
        .args(["-shared", "-fPIC", "-o"])
        .args([&library, &source])
        .arg("-ldl")
        .output()
        .expect("a C compiler");
    assert!(built.status.success(), "cc: {built:?}");
    (dir, library)
});

/// A cleaning process that stopped itself at a known point. It is killed when
/// the test ends early. Output goes to a file, so a full pipe cannot block it.
struct Stopped {
    child: Child,
    log: PathBuf,
    /// Its existence lets the process go on.
    go: PathBuf,
    /// The checkout that the stop is about.
    bucket: String,
}

impl Stopped {
    fn start(lab: &Lab, at: &str, args: &[&str]) -> Self {
        let log = lab.dir.path().join("clean.log");
        let report = lab.dir.path().join("stopped-at");
        let go = lab.dir.path().join("stopped-at.go");
        for old in [&report, &go] {
            let _ = fs::remove_file(old);
        }
        let library = &STOPPER_LIBRARY.1;
        let file = File::create(&log).unwrap();
        let child = lab
            .clean_command(args)
            .env("DYLD_INSERT_LIBRARIES", library)
            .env("LD_PRELOAD", library)
            .env("LOCT_TEST_STOP", at)
            .env("LOCT_TEST_REPORT", &report)
            .stdout(file.try_clone().unwrap())
            .stderr(file)
            .spawn()
            .unwrap();
        let mut stopped = Self {
            child,
            log,
            go,
            bucket: String::new(),
        };
        let end = Instant::now() + DEADLINE;
        while !report.exists() {
            if let Some(status) = stopped.child.try_wait().unwrap() {
                panic!(
                    "cleaning never reached the point '{at}' ({status}): {}",
                    stopped.text()
                );
            }
            assert!(Instant::now() < end, "cleaning hangs: {}", stopped.text());
            std::thread::sleep(Duration::from_millis(5));
        }
        stopped.bucket = fs::read_to_string(report).unwrap();
        stopped
    }

    fn text(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn resume(mut self) -> Ran {
        File::create(&self.go).unwrap();
        let end = Instant::now() + DEADLINE;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return Ran {
                    ok: status.success(),
                    code: status.code(),
                    text: self.text(),
                };
            }
            assert!(Instant::now() < end, "cleaning hangs: {}", self.text());
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Stopped {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// `flock` held by this process, which is another process for `loct`.
fn hold(path: &Path, shared: bool) -> File {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .unwrap();
    let held = if shared {
        FileExt::try_lock_shared(&file)
    } else {
        FileExt::try_lock_exclusive(&file)
    };
    assert!(held.unwrap(), "lock {}", path.display());
    file
}

/// Closing the file is not enough: a program started by a parallel test can
/// inherit the open file for a moment, and with it the lock.
fn release(held: File) {
    FileExt::unlock(&held).unwrap();
}

/// Version 0.17.4 holds a shared `flock` on `checkouts/<id>.lease` while it
/// reads `snapshot.db`. While it writes, it holds an exclusive `flock` on
/// `locks/<id>.lock` and no lease. The current version uses other lock files.
/// Only that one lock is held here, so nothing else can protect the store.
fn hold_as_older_version(lab: &Lab, repo: &Repo, holder: &str) -> File {
    if holder == "reader" {
        hold(&repo.bucket.with_extension("lease"), true)
    } else {
        let name = format!("{}.lock", repo.id);
        hold(&lab.cache().join("locks").join(name), false)
    }
}

fn bucket_lock(lab: &Lab, id: &str) -> PathBuf {
    lab.cache().join("locks").join(format!("{id}.v15.lock"))
}

// --- 1: stores of an older version -----------------------------------------

#[test]
fn retired_stores_go_first_and_current_stores_stay_when_that_meets_the_budget() {
    let lab = Lab::new();
    let repos = [lab.repo("alpha"), lab.repo("beta"), lab.repo("gamma")];
    lab.keep_only_checkouts();
    // The oldest current store is far older than the budget needs it to be.
    for (repo, days) in repos.iter().zip([30, 20, 10]) {
        age(&repo.db(), days);
    }
    let budget = lab.bytes() + 1024;
    let retired: u64 = repos.iter().map(|repo| plant_retired(repo, 300_000)).sum();
    assert!(
        retired > budget,
        "the retired stores alone break the budget"
    );

    let ran = lab.clean(&["--max-size", &budget.to_string(), "--force"]);

    for repo in &repos {
        assert!(repo.db().is_file(), "current store removed: {}", ran.text);
        assert_eq!(retired_left(repo), [""; 0], "{}", ran.text);
    }
    assert!(ran.ok, "{}", ran.text);
    assert!(lab.bytes() <= budget);
}

fn removes_the_whole_retired_family_and_nothing_similar(mode: &str) {
    let lab = Lab::new();
    let repo = lab.repo("alpha");
    lab.keep_only_checkouts();
    let budget = (lab.bytes() + 16 * 1024).to_string();
    fs::copy(repo.db(), repo.retired()).unwrap();
    for suffix in &RETIRED_SUFFIXES[1..] {
        put(repo.bucket.join(format!("{RETIRED_DB}{suffix}")), 40_000);
    }
    for name in retired_left(&repo) {
        age(&repo.bucket.join(name), 40);
    }
    // The rest of the bucket is not a store. Small files keep the budget
    // reachable.
    let foreign: Vec<PathBuf> = [
        "context-atlas/keep.md",
        "proc_macro_cache/entry.json",
        "mcp-payloads/answer.json",
        "mcp-payloads/snapshot.db",
        "mcp-acquire-v15.lock",
        "aicx-overlay.refresh-error.v1.txt",
        "notes.txt",
        "snapshot.db.bak",
        "snapshot.db-old",
        "snapshot.dbx",
        "my-snapshot.db",
        "snapshot-v99.db",
    ]
    .iter()
    .map(|name| put(repo.bucket.join(name), 16))
    .collect();

    let root = repo.root.to_str().unwrap();
    let ran = match mode {
        "max-size" => lab.clean(&["--max-size", &budget, "--force"]),
        "older-than" => lab.clean(&["--older-than", "5d", "--force"]),
        "project" => lab.clean(&["--project", root, "--force"]),
        _ => lab.clean(&["--all", "--force"]),
    };

    assert_eq!(retired_left(&repo), [""; 0], "{mode}: {}", ran.text);
    for path in &foreign {
        assert!(path.is_file(), "{mode} removed {}", path.display());
    }
    let keeps_current = matches!(mode, "max-size" | "older-than");
    assert_eq!(repo.db().is_file(), keeps_current, "{mode}: {}", ran.text);
    assert!(ran.ok, "{mode}: {}", ran.text);
}

#[test]
fn max_size_removes_the_retired_family_and_nothing_with_a_similar_name() {
    removes_the_whole_retired_family_and_nothing_similar("max-size");
}

#[test]
fn older_than_removes_the_retired_family_and_nothing_with_a_similar_name() {
    removes_the_whole_retired_family_and_nothing_similar("older-than");
}

#[test]
fn project_removes_the_retired_family_and_nothing_with_a_similar_name() {
    removes_the_whole_retired_family_and_nothing_similar("project");
}

#[test]
fn all_removes_the_retired_family_and_nothing_with_a_similar_name() {
    removes_the_whole_retired_family_and_nothing_similar("all");
}

/// The index of another installed version, last used `days` ago.
fn plant_other_version(repo: &Repo, days: u64) -> PathBuf {
    let path = repo.bucket.join("snapshot-v15.db");
    fs::copy(repo.db(), &path).unwrap();
    let used = SystemTime::now() - Duration::from_secs(days * DAY);
    let times = fs::FileTimes::new()
        .set_modified(used - Duration::from_secs(60))
        .set_accessed(used);
    File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_times(times)
        .unwrap();
    path
}

/// The preview announces a removal exactly when the forced run removes.
fn other_version_after_cleaning(days: u64, args: &[&str]) -> bool {
    let lab = Lab::new();
    let repo = lab.repo("alpha");
    let other = plant_other_version(&repo, days);
    let preview = lab.clean(args);
    assert!(other.is_file(), "a preview removes nothing");
    let forced = lab.clean(&[args, &["--force"]].concat());
    assert_eq!(
        counted(&preview, "retired").unwrap_or(0),
        counted(&forced, "retired").unwrap_or(0),
        "{args:?}\npreview: {}\nforced: {}",
        preview.text,
        forced.text
    );
    other.is_file()
}

#[test]
fn an_age_limit_keeps_a_recent_index_of_another_version() {
    assert!(other_version_after_cleaning(0, &["--older-than", "30d"]));
    assert!(other_version_after_cleaning(20, &["--older-than", "30d"]));
}

#[test]
fn an_age_limit_removes_an_old_index_of_another_version() {
    assert!(!other_version_after_cleaning(40, &["--older-than", "30d"]));
}

#[test]
fn a_size_limit_previews_the_index_of_another_version() {
    assert!(!other_version_after_cleaning(0, &["--max-size", "1GB"]));
}

#[test]
fn a_full_clean_previews_the_index_of_another_version() {
    assert!(!other_version_after_cleaning(0, &["--all"]));
}

/// Side files that an older version left without their database hold nothing.
#[test]
fn a_leftover_of_another_version_does_not_stay_forever() {
    for rest in ["", "db-shm", "db-wal", "db.invalid", "reuse-fence"] {
        let lab = Lab::new();
        let repo = lab.repo("alpha");
        let shared = lab
            .cache()
            .join("blobs/loctree-structural-v15-old/analyses.db");
        fs::create_dir_all(shared.parent().unwrap()).unwrap();
        fs::copy(lab.seed_db(), &shared).unwrap();
        age(&shared, 40);
        let rest = (!rest.is_empty()).then(|| {
            let path = put(repo.bucket.join(format!("snapshot-v15.{rest}")), 0);
            age(&path, 40);
            path
        });
        let ran = lab.clean(&["--older-than", "30d", "--force"]);
        assert!(ran.ok, "{rest:?}: {}", ran.text);
        assert!(!shared.exists(), "{rest:?}: {}", ran.text);
        assert!(rest.iter().all(|path| !path.exists()), "{}", ran.text);
        assert!(repo.db().is_file(), "{}", ran.text);
    }
}

/// An interrupted older version can leave an object without its payload.
#[test]
fn an_unfinished_shared_object_does_not_stop_cleaning() {
    let lab = Lab::new();
    let repo = lab.repo("alpha");
    let objects = lab.cache().join("objects");
    let empty = objects.join("a".repeat(64));
    fs::create_dir_all(&empty).unwrap();
    let no_payload = objects.join("b".repeat(64));
    put(no_payload.join("lease"), 0);
    let ran = lab.clean(&["--all", "--force"]);
    assert!(ran.ok, "{}", ran.text);
    assert!(!repo.db().exists(), "{}", ran.text);
    assert!(!empty.exists() && !no_payload.exists(), "{}", ran.text);
    let again = lab.clean(&["--all", "--force"]);
    assert!(again.ok, "{}", again.text);
}

/// Cleaning stays inside the cache, wherever a link in it leads.
#[test]
fn cleaning_does_not_follow_an_atlas_link_out_of_the_cache() {
    for linked in ["context-atlas", "context-atlas/runs"] {
        let lab = Lab::new();
        let repo = lab.repo("alpha");
        let outside = lab.dir.path().join("outside");
        for task in 0..6 {
            put(outside.join(format!("task-{task}/manifest.json")), 2);
            put(outside.join(format!("runs/task-{task}/manifest.json")), 2);
        }
        let link = repo.bucket.join(linked);
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        if link.exists() {
            fs::remove_dir_all(&link).unwrap();
        }
        symlink(&outside, &link).unwrap();
        let before = listing(&outside);
        let root = repo.root.to_str().unwrap();
        for args in [&["--project", root, "--force"][..], &["--all", "--force"]] {
            let ran = lab.clean(args);
            assert_eq!(listing(&outside), before, "{linked}: {}", ran.text);
        }
    }
}

#[cfg(target_os = "macos")]
fn flag(value: &str, path: &Path) {
    let done = Command::new("/usr/bin/chflags")
        .arg(value)
        .arg(path)
        .status();
    assert!(done.unwrap().success());
}

/// The removal stops at the database. What is left must not be read again,
/// whether or not it was marked before.
#[cfg(target_os = "macos")]
#[test]
fn a_database_that_could_not_be_removed_is_marked_invalid() {
    for marked in [false, true] {
        let lab = Lab::new();
        let repo = lab.repo("alpha");
        let marker = repo.bucket.join(format!("{SNAPSHOT_DB_FILE}.invalid"));
        if marked {
            put(marker.clone(), 0);
        }
        flag("uchg", &repo.db());
        let ran = lab.clean(&["--all", "--force"]);
        let (kept, invalid) = (repo.db().is_file(), marker.is_file());
        flag("nouchg", &repo.db());
        assert!(!ran.ok && kept, "marked {marked}: {}", ran.text);
        assert!(invalid, "marked {marked}: {}", ran.text);
    }
}

/// A journal without its database would be applied to the next database of
/// that name. So the database is the last file to go.
#[cfg(target_os = "macos")]
#[test]
fn a_database_stays_until_its_journal_is_gone() {
    let lab = Lab::new();
    let repo = lab.repo("alpha");
    let journal = put(repo.bucket.join(format!("{SNAPSHOT_DB_FILE}-wal")), 0);
    flag("uchg", &journal);
    let ran = lab.clean(&["--all", "--force"]);
    let kept = repo.db().is_file();
    flag("nouchg", &journal);
    assert!(!ran.ok, "the index was not removed: {}", ran.text);
    assert!(kept, "only the journal is left: {}", ran.text);
}

fn cleans_a_checkout_with_only_a_retired_store(by_project: bool) {
    let lab = Lab::new();
    let repo = lab.repo("alpha");
    lab.keep_only_checkouts();
    plant_retired(&repo, 100_000);
    fs::remove_file(repo.db()).unwrap();

    let ran = if by_project {
        lab.clean(&["--project", repo.root.to_str().unwrap(), "--force"])
    } else {
        lab.clean(&["--max-size", "1KB", "--force"])
    };

    assert!(ran.ok, "by_project={by_project}: {}", ran.text);
    assert_eq!(retired_left(&repo), [""; 0], "{}", ran.text);
}

#[test]
fn project_cleans_a_checkout_with_only_a_retired_store() {
    cleans_a_checkout_with_only_a_retired_store(true);
}

#[test]
fn max_size_cleans_a_checkout_with_only_a_retired_store() {
    cleans_a_checkout_with_only_a_retired_store(false);
}

fn keeps_a_retired_store_until_it_is_free(holder: &str, mode: &str) {
    let lab = Lab::new();
    let used = lab.repo("used");
    let idle = lab.repo("idle");
    lab.keep_only_checkouts();
    let budget = (lab.bytes() + 1024).to_string();
    plant_retired(&used, 200_000);
    plant_retired(&idle, 200_000);
    let clean = || match mode {
        "max-size" => lab.clean(&["--max-size", &budget, "--force"]),
        "older-than" => lab.clean(&["--older-than", "5d", "--force"]),
        _ => lab.clean(&["--all", "--force"]),
    };
    let held = hold_as_older_version(&lab, &used, holder);

    let ran = clean();
    assert!(used.retired().is_file(), "{holder}: {}", ran.text);
    assert_eq!(
        retired_left(&idle),
        [""; 0],
        "{holder}: a store in use must not stop the others: {}",
        ran.text
    );
    assert!(
        ran.names(&used.id, BUSY),
        "{holder}: the kept store and the reason are reported: {}",
        ran.text
    );

    release(held);
    let ran = clean();
    assert!(ran.ok, "{holder}: {}", ran.text);
    assert_eq!(retired_left(&used), [""; 0], "{holder}: {}", ran.text);
}

#[test]
fn max_size_keeps_a_retired_store_read_by_an_older_version() {
    keeps_a_retired_store_until_it_is_free("reader", "max-size");
}

#[test]
fn max_size_keeps_a_retired_store_written_by_an_older_version() {
    keeps_a_retired_store_until_it_is_free("writer", "max-size");
}

#[test]
fn older_than_keeps_a_retired_store_read_by_an_older_version() {
    keeps_a_retired_store_until_it_is_free("reader", "older-than");
}

#[test]
fn older_than_keeps_a_retired_store_written_by_an_older_version() {
    keeps_a_retired_store_until_it_is_free("writer", "older-than");
}

#[test]
fn all_keeps_a_retired_store_read_by_an_older_version() {
    keeps_a_retired_store_until_it_is_free("reader", "all");
}

#[test]
fn all_keeps_a_retired_store_written_by_an_older_version() {
    keeps_a_retired_store_until_it_is_free("writer", "all");
}

// --- 2: fixed cache contents -----------------------------------------------

#[test]
fn an_unreachable_size_limit_keeps_fixed_files_and_removes_free_stores() {
    let lab = Lab::new();
    let repos = [lab.repo("alpha"), lab.repo("beta")];
    lab.keep_only_checkouts();
    let atlas = put(repos[0].bucket.join("context-atlas/big.md"), 600_000);
    let unknown = put(repos[1].bucket.join("notes.bin"), 600_000);
    // Without any store the cache would still be above this budget.
    let args = ["--max-size", "500KB"];

    let before = listing(&lab.cache());
    let preview = lab.clean(&args);
    assert_eq!(listing(&lab.cache()), before, "{}", preview.text);
    let forced = lab.clean(&["--max-size", "500KB", "--force"]);

    assert_eq!(kept(&repos), [false, false], "{}", forced.text);
    assert_eq!(fs::read(atlas).unwrap(), vec![0; 600_000]);
    assert_eq!(fs::read(unknown).unwrap(), vec![0; 600_000]);
    for ran in [preview, forced] {
        assert_eq!(counted(&ran, "current"), Some(2), "{}", ran.text);
        assert!(!ran.ok, "the size limit is missed: {}", ran.text);
        assert!(
            ran.text.to_lowercase().contains("atlas"),
            "the output names what fills the cache: {}",
            ran.text
        );
    }
}

/// Four checkouts whose directory order is the reverse of their age.
fn aged_checkouts(lab: &Lab) -> Vec<Repo> {
    let mut repos: Vec<Repo> = ["one", "two", "three", "four"]
        .iter()
        .map(|name| lab.repo(name))
        .collect();
    lab.keep_only_checkouts();
    repos.sort_by(|a, b| b.id.cmp(&a.id));
    for (repo, days) in repos.iter().zip([40, 30, 20, 10]) {
        age(&repo.db(), days);
    }
    repos
}

fn kept(repos: &[Repo]) -> Vec<bool> {
    repos.iter().map(|repo| repo.db().is_file()).collect()
}

#[test]
fn of_equal_stores_the_oldest_go_and_no_more_than_needed() {
    let lab = Lab::new();
    let repos = aged_checkouts(&lab);
    // Room for all but one and a half stores: two have to go.
    let budget = lab.bytes() - repos[0].db_len() - repos[1].db_len() / 2;

    let ran = lab.clean(&["--max-size", &budget.to_string(), "--force"]);

    assert!(ran.ok, "{}", ran.text);
    assert_eq!(kept(&repos), [false, false, true, true], "{}", ran.text);
}

#[test]
fn eviction_counts_retired_stores_before_it_takes_a_current_one() {
    let lab = Lab::new();
    let repos = aged_checkouts(&lab);
    // One current store more than the budget allows, after the retired ones.
    let budget = lab.bytes() - repos[0].db_len() / 2;
    for repo in &repos {
        plant_retired(repo, 100_000);
    }

    let ran = lab.clean(&["--max-size", &budget.to_string(), "--force"]);

    assert!(ran.ok, "{}", ran.text);
    assert_eq!(kept(&repos), [false, true, true, true], "{}", ran.text);
    for repo in &repos {
        assert_eq!(retired_left(repo), [""; 0]);
    }
}

// --- 3 and 5: other commands while cleaning measures -----------------------

/// Run `loct` with a short lock wait, which only makes a blocked command fail
/// sooner.
fn impatient(lab: &Lab, repo: &Repo, args: &[&str]) -> Ran {
    lab.loct(&repo.root)
        .env("LOCT_LOCK_TIMEOUT_MS", "500")
        .args(args)
        .output()
        .unwrap()
        .into()
}

#[test]
fn other_commands_work_while_cleaning_measures() {
    let lab = Lab::new();
    let repos = [lab.repo("alpha"), lab.repo("beta")];
    let cleaning = Stopped::start(&lab, "second", &["--max-size", "1GB", "--force"]);

    let mut results = Vec::new();
    for (repo, name) in repos.iter().zip(["alpha", "beta"]) {
        write_source(&repo.root, name, 2);
        let changed = format!("{name}_2");
        results.push(impatient(&lab, repo, &["scan"]));
        results.push(impatient(&lab, repo, &["find", "--literal", &changed]));
    }

    let cleaned = cleaning.resume();
    for ran in results {
        assert!(ran.ok, "a command while measuring: {}", ran.text);
    }
    assert!(cleaned.ok, "{}", cleaned.text);
    assert_eq!(kept(&repos), [true, true], "{}", cleaned.text);
}

#[test]
fn a_store_that_is_renewed_after_it_was_measured_is_kept() {
    let lab = Lab::new();
    let repos = [lab.repo("alpha"), lab.repo("beta")];
    for repo in &repos {
        age(&repo.db(), 30);
    }
    let cleaning = Stopped::start(&lab, "second", &["--older-than", "5d", "--force"]);
    let (measured, other) = if cleaning.bucket == repos[0].id {
        (&repos[0], &repos[1])
    } else {
        (&repos[1], &repos[0])
    };
    assert_eq!(cleaning.bucket, measured.id);

    write_source(&measured.root, "renewed", 1);
    let scan = impatient(&lab, measured, &["scan"]);

    let cleaned = cleaning.resume();
    assert!(scan.ok, "scan while measuring: {}", scan.text);
    assert!(measured.db().is_file(), "{}", cleaned.text);
    assert!(!other.db().exists(), "{}", cleaned.text);
}

#[test]
fn seed_rows_of_a_checkout_written_while_cleaning_measures_survive() {
    let lab = Lab::new();
    let early = lab.repo("early");
    lab.repo("other");
    // The row of the first revision becomes unused, so there is work to do.
    write_source(&early.root, "early", 2);
    lab.scan(&early.root);
    assert_eq!(lab.seed_rows("src/early.rs"), 2);
    let clean = ["--max-size", "1GB", "--force"];
    let cleaning = Stopped::start(&lab, "second", &clean);

    let late = lab.repo("late");
    assert_eq!(lab.seed_rows("src/late.rs"), 1, "the scan recorded its row");

    let cleaned = cleaning.resume();
    assert!(late.db().is_file());
    assert_eq!(lab.seed_rows("src/late.rs"), 1, "{}", cleaned.text);

    // The unused row does go, at the latest when nothing else is running.
    let again = lab.clean(&clean);
    assert!(again.ok, "{}", again.text);
    assert_eq!(lab.seed_rows("src/early.rs"), 1, "{}", again.text);
    assert_eq!(lab.seed_rows("src/late.rs"), 1, "{}", again.text);
}

// --- 4: a busy bucket ------------------------------------------------------

/// The free stores are larger than the busy one, so a budget exists that is
/// met without the busy store but only if both free ones go.
fn skips_a_busy_bucket_and_cleans_the_rest(mode: &str) {
    let lab = Lab::new();
    let busy = lab.repo("busy");
    let free = [lab.repo("first"), lab.repo("second")];
    lab.keep_only_checkouts();
    for repo in &free {
        age(&put(sidecar(&repo.db(), ".corrupt"), 100_000), 30);
    }
    // The busy store is the oldest, so it would go before a newer one like it.
    for (repo, days) in free.iter().zip([30, 30]).chain([(&busy, 40)]) {
        age(&repo.db(), days);
    }
    let clean = |budget: u64| match mode {
        "max-size" => lab.clean(&["--max-size", &budget.to_string(), "--force"]),
        "older-than" => lab.clean(&["--older-than", "5d", "--force"]),
        _ => lab.clean(&["--all", "--force"]),
    };
    let held = hold(&bucket_lock(&lab, &busy.id), false);

    let ran = clean(busy.db_len() + 1024);

    assert!(busy.db().is_file(), "{mode:?}: {}", ran.text);
    assert_eq!(kept(&free), [false, false], "{mode:?}: {}", ran.text);
    assert!(
        ran.names(&busy.id, BUSY),
        "{mode:?}: the skipped bucket and the reason are reported: {}",
        ran.text
    );
    assert!(ran.code.is_some(), "{mode:?}: ended by a signal");

    release(held);
    let ran = clean(1024);
    assert!(ran.ok, "{mode:?}: {}", ran.text);
    assert!(!busy.db().exists(), "{mode:?}: {}", ran.text);
}

#[test]
fn max_size_skips_a_busy_bucket_and_cleans_the_rest() {
    skips_a_busy_bucket_and_cleans_the_rest("max-size");
}

#[test]
fn older_than_skips_a_busy_bucket_and_cleans_the_rest() {
    skips_a_busy_bucket_and_cleans_the_rest("older-than");
}

#[test]
fn all_skips_a_busy_bucket_and_cleans_the_rest() {
    skips_a_busy_bucket_and_cleans_the_rest("all");
}

// --- 6: the message for a waiting process ----------------------------------

#[test]
fn a_process_that_waits_for_cleaning_is_told_so() {
    let lab = Lab::new();
    let repo = lab.repo("alpha");
    age(&repo.db(), 30);
    let cleaning = Stopped::start(&lab, "locked", &["--older-than", "5d", "--force"]);
    assert_eq!(cleaning.bucket, repo.id);

    write_source(&repo.root, "alpha", 2);
    let waiting = impatient(&lab, &repo, &["scan"]);

    let cleaned = cleaning.resume();
    assert!(
        waiting.names("cache", &["clean"]),
        "the waiting command names cache cleaning: {}",
        waiting.text
    );
    assert!(cleaned.code.is_some(), "{}", cleaned.text);
    lab.scan(&repo.root);
}

// --- 7: the dry run --------------------------------------------------------

/// Run the dry and the forced clean on two copies of one cache. `evicted` is
/// the number of current stores that have to go besides the retired ones.
fn dry_and_forced_runs_agree(with_retired: bool, evicted: usize) {
    let lab = Lab::new();
    let repos = aged_checkouts(&lab);
    put(repos[0].bucket.join("context-atlas/keep.md"), 5_000);
    let stores: u64 = repos[..evicted].iter().map(Repo::db_len).sum();
    let budget = (lab.bytes() - stores + 1024).to_string();
    let retired: u64 = if with_retired {
        repos.iter().map(|repo| plant_retired(repo, 150_000)).sum()
    } else {
        0
    };
    let expected = human(retired + stores);
    let copy = lab.dir.path().join("copy");
    let copied = Command::new("cp")
        .arg("-Rp")
        .arg(lab.cache())
        .arg(&copy)
        .status()
        .unwrap();
    assert!(copied.success());

    let dry: Ran = lab
        .clean_command(&["--max-size", &budget])
        .env("LOCT_CACHE_DIR", &copy)
        .output()
        .unwrap()
        .into();
    let forced = lab.clean(&["--max-size", &budget, "--force"]);

    for (name, ran) in [("dry", &dry), ("forced", &forced)] {
        assert!(
            ran.text.contains(&expected),
            "the {name} run must state {expected}.\ndry: {}\nforced: {}",
            dry.text,
            forced.text
        );
    }
    let survivors: Vec<bool> = (0..repos.len()).map(|index| index >= evicted).collect();
    assert_eq!(kept(&repos), survivors, "{}", forced.text);
    assert!(forced.ok, "{}", forced.text);
}

#[test]
fn dry_and_forced_runs_agree_on_current_stores() {
    dry_and_forced_runs_agree(false, 2);
}

#[test]
fn dry_and_forced_runs_agree_on_retired_stores() {
    dry_and_forced_runs_agree(true, 0);
}

#[test]
fn dry_and_forced_runs_agree_on_retired_and_current_stores() {
    dry_and_forced_runs_agree(true, 2);
}

/// A dry run that adds files changes the numbers of the next run.
#[test]
fn a_dry_run_does_not_change_the_cache() {
    let lab = Lab::new();
    let repo = lab.repo("alpha");
    plant_retired(&repo, 1_000);
    let before = listing(&lab.cache());

    lab.clean(&["--max-size", "1KB"]);

    let after = listing(&lab.cache());
    let changed: Vec<_> = after
        .iter()
        .filter(|entry| !before.contains(entry))
        .chain(before.iter().filter(|entry| !after.contains(entry)))
        .collect();
    assert!(changed.is_empty(), "changed: {changed:?}");
}

// --- stores with SQLite sidecars -------------------------------------------
//
// A store that has been used has `-wal` and `-shm` beside it. Cleaning opens
// the stores only when there is a seed store, so these tests keep `blobs/`.

/// What was there before: `Reader` leaves an empty WAL, `Unclean` one with
/// committed frames that are not in the database file yet.
#[derive(Clone, Copy, Debug)]
enum Left {
    Reader,
    Unclean,
}

fn sidecar(db: &Path, suffix: &str) -> PathBuf {
    let mut name = db.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// The database and its sidecars that exist.
fn family(db: &Path) -> Vec<PathBuf> {
    ["", "-wal", "-shm"]
        .iter()
        .map(|suffix| sidecar(db, suffix))
        .filter(|path| path.exists())
        .collect()
}

fn family_len(db: &Path) -> u64 {
    family(db)
        .iter()
        .map(|path| fs::metadata(path).unwrap().len())
        .sum()
}

fn age_family(db: &Path, days: u64) {
    for path in family(db) {
        age(&path, days);
    }
}

/// Everything that belongs to a store of either name.
fn store_files(repo: &Repo) -> Vec<String> {
    let Ok(entries) = fs::read_dir(&repo.bucket) else {
        return Vec::new();
    };
    entries
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.starts_with("snapshot"))
        .collect()
}

/// Run `change` while another connection reads, and keep the files of that
/// moment. The reader stops SQLite from moving the WAL into the database.
fn without_checkpoint(db: &Path, change: impl FnOnce()) {
    let open = rusqlite::Connection::open(db).unwrap();
    open.execute_batch("BEGIN; SELECT COUNT(*) FROM meta;")
        .unwrap();
    change();
    let aside = TempDir::new().unwrap();
    let files = family(db);
    assert_eq!(files.len(), 3, "a store in use has both sidecars");
    for path in &files {
        fs::copy(path, aside.path().join(path.file_name().unwrap())).unwrap();
    }
    drop(open);
    for path in &files {
        fs::copy(aside.path().join(path.file_name().unwrap()), path).unwrap();
    }
    assert!(fs::metadata(sidecar(db, "-wal")).unwrap().len() > 0);
}

/// Commit one row without moving it into the database file.
fn commit_frame(db: &Path) -> rusqlite::Connection {
    let connection = rusqlite::Connection::open(db).unwrap();
    connection
        .execute_batch(
            "PRAGMA wal_autocheckpoint = 0;
             INSERT OR REPLACE INTO meta VALUES ('test_frame', 'x');",
        )
        .unwrap();
    connection
}

fn leave_sidecars(db: &Path, left: Left) {
    match left {
        Left::Reader => {
            let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY;
            rusqlite::Connection::open_with_flags(db, flags)
                .unwrap()
                .query_row("SELECT COUNT(*) FROM meta", [], |row| row.get::<_, i64>(0))
                .unwrap();
        }
        Left::Unclean => without_checkpoint(db, || drop(commit_frame(db))),
    }
    assert_eq!(family(db).len(), 3, "{left:?}");
}

/// Checkouts that have been used, from the oldest to the newest.
fn used_checkouts(lab: &Lab, left: Left, days: &[u64]) -> Vec<Repo> {
    let mut repos: Vec<Repo> = ["one", "two", "three", "four"][..days.len()]
        .iter()
        .map(|name| lab.repo(name))
        .collect();
    repos.sort_by(|a, b| b.id.cmp(&a.id));
    for (repo, days) in repos.iter().zip(days) {
        leave_sidecars(&repo.db(), left);
        age_family(&repo.db(), *days);
    }
    leave_sidecars_of_seeds(lab);
    repos
}

fn leave_sidecars_of_seeds(lab: &Lab) {
    let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY;
    rusqlite::Connection::open_with_flags(lab.seed_db(), flags)
        .unwrap()
        .query_row("SELECT COUNT(*) FROM analyses", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap();
}

/// The content hash of the only file that a store lists.
fn listed_hash(db: &Path) -> String {
    let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY;
    rusqlite::Connection::open_with_flags(db, flags)
        .unwrap()
        .query_row("SELECT content_hash FROM files", [], |row| row.get(0))
        .unwrap()
}

fn seed_hashes(lab: &Lab) -> BTreeSet<String> {
    rusqlite::Connection::open(lab.seed_db())
        .unwrap()
        .prepare("SELECT content_hash FROM analyses")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(|row| row.unwrap())
        .collect()
}

fn hashes(of: &[&String]) -> BTreeSet<String> {
    of.iter().map(|hash| hash.to_string()).collect()
}

fn a_tight_budget_evicts_used_stores(left: Left) {
    let lab = Lab::new();
    let repos = used_checkouts(&lab, left, &[30, 20, 10]);
    let budget = lab.bytes() - family_len(&repos[0].db()) - family_len(&repos[1].db()) / 2;

    let ran = lab.clean(&["--max-size", &budget.to_string(), "--force"]);

    assert_eq!(kept(&repos), [false, false, true], "{}", ran.text);
    for repo in &repos[..2] {
        assert_eq!(store_files(repo), [""; 0], "{}", ran.text);
    }
    assert!(ran.ok, "{}", ran.text);
    assert!(lab.bytes() <= budget, "{}", ran.text);
}

#[test]
fn a_tight_budget_evicts_stores_that_were_read() {
    a_tight_budget_evicts_used_stores(Left::Reader);
}

#[test]
fn a_tight_budget_evicts_stores_after_an_unclean_exit() {
    a_tight_budget_evicts_used_stores(Left::Unclean);
}

fn dry_runs_do_not_renew_a_store(left: Left) {
    let lab = Lab::new();
    let repos = used_checkouts(&lab, left, &[30, 1]);
    for _ in 0..2 {
        lab.clean(&["--older-than", "5d"]);
        lab.clean(&["--max-size", "1KB"]);
    }

    let ran = lab.clean(&["--older-than", "5d", "--force"]);

    assert_eq!(kept(&repos), [false, true], "{}", ran.text);
}

#[test]
fn dry_runs_do_not_renew_a_store_that_was_read() {
    dry_runs_do_not_renew_a_store(Left::Reader);
}

#[test]
fn dry_runs_do_not_renew_a_store_after_an_unclean_exit() {
    dry_runs_do_not_renew_a_store(Left::Unclean);
}

fn a_loct_reader_does_not_renew_a_store(used_before: bool) {
    let lab = Lab::new();
    let old = lab.repo("old");
    let young = lab.repo("young");
    if used_before {
        leave_sidecars(&old.db(), Left::Reader);
    }
    age_family(&old.db(), 30);
    let find = lab
        .loct(&old.root)
        .args(["find", "--literal", "old_1"])
        .output()
        .unwrap();
    assert!(Ran::from(find).ok);
    assert_eq!(family(&old.db()).len(), 3, "the reader opened the store");

    let ran = lab.clean(&["--older-than", "5d", "--force"]);

    assert!(young.db().is_file());
    assert_eq!(store_files(&old), [""; 0], "{}", ran.text);
}

#[test]
fn another_loct_reader_does_not_renew_a_store() {
    a_loct_reader_does_not_renew_a_store(true);
}

/// The first reader creates an empty WAL with the current time.
#[test]
fn the_first_loct_reader_does_not_renew_a_store() {
    a_loct_reader_does_not_renew_a_store(false);
}

#[test]
fn the_first_reader_does_not_renew_a_retired_store() {
    let lab = Lab::new();
    let repo = lab.repo("alpha");
    fs::copy(repo.db(), repo.retired()).unwrap();
    age(&repo.retired(), 30);
    leave_sidecars(&repo.retired(), Left::Reader);

    let ran = lab.clean(&["--older-than", "5d", "--force"]);

    assert!(repo.db().is_file(), "{}", ran.text);
    assert_eq!(retired_left(&repo), [""; 0], "{}", ran.text);
}

/// The stores have the same size, so the oldest one goes in each run.
fn repeated_runs_keep_the_order(left: Left) {
    let lab = Lab::new();
    let repos = used_checkouts(&lab, left, &[40, 30, 20, 10]);
    for oldest in 0..3 {
        let budget = (lab.bytes() - family_len(&repos[oldest].db()) / 2).to_string();
        lab.clean(&["--max-size", &budget]);
        let ran = lab.clean(&["--max-size", &budget, "--force"]);
        let expected: Vec<bool> = (0..repos.len()).map(|index| index > oldest).collect();
        assert_eq!(kept(&repos), expected, "run {oldest}: {}", ran.text);
    }
}

#[test]
fn repeated_runs_evict_read_stores_from_the_oldest() {
    repeated_runs_keep_the_order(Left::Reader);
}

#[test]
fn repeated_runs_evict_stores_after_an_unclean_exit_from_the_oldest() {
    repeated_runs_keep_the_order(Left::Unclean);
}

/// Change one store after it was measured. It is kept, the other one goes.
fn a_changed_store_is_kept(retired: bool, replaced: bool) {
    let lab = Lab::new();
    let repos = used_checkouts(&lab, Left::Reader, &[30, 30]);
    let store = |repo: &Repo| if retired { repo.retired() } else { repo.db() };
    if retired {
        for repo in &repos {
            fs::copy(repo.db(), repo.retired()).unwrap();
            leave_sidecars(&repo.retired(), Left::Reader);
            age_family(&repo.retired(), 30);
            age_family(&repo.db(), 0);
        }
    }
    let cleaning = Stopped::start(&lab, "second", &["--older-than", "5d", "--force"]);
    let measured = repos
        .iter()
        .position(|repo| repo.id == cleaning.bucket)
        .unwrap();
    let db = store(&repos[measured]);

    let open = if replaced {
        // Same length and same time, only another file.
        let before = fs::metadata(&db).unwrap();
        let other = db.with_file_name("incoming");
        fs::copy(&db, &other).unwrap();
        File::open(&other)
            .unwrap()
            .set_modified(before.modified().unwrap())
            .unwrap();
        fs::rename(&other, &db).unwrap();
        None
    } else {
        Some(commit_frame(&db))
    };
    let changed = fs::read(sidecar(&db, "-wal")).unwrap();
    assert_eq!(changed.is_empty(), replaced);

    let ran = cleaning.resume();

    assert!(db.is_file(), "a changed store was removed: {}", ran.text);
    assert_eq!(fs::read(sidecar(&db, "-wal")).unwrap(), changed);
    assert!(
        ran.names(&repos[measured].id, &["changed", "busy"]),
        "the kept store and the reason are reported: {}",
        ran.text
    );
    let other = store(&repos[1 - measured]);
    assert_eq!(family(&other), Vec::<PathBuf>::new(), "{}", ran.text);
    drop(open);
}

#[test]
fn a_current_store_with_new_wal_frames_is_kept() {
    a_changed_store_is_kept(false, false);
}

#[test]
fn a_replaced_current_store_is_kept() {
    a_changed_store_is_kept(false, true);
}

#[test]
fn a_retired_store_with_new_wal_frames_is_kept() {
    a_changed_store_is_kept(true, false);
}

#[test]
fn a_replaced_retired_store_is_kept() {
    a_changed_store_is_kept(true, true);
}

/// Both stores lie side by side, each with its sidecars.
fn nothing_of_a_removed_store_stays(mode: &str) {
    for left in [Left::Reader, Left::Unclean] {
        let lab = Lab::new();
        let repo = lab.repo("alpha");
        fs::copy(repo.db(), repo.retired()).unwrap();
        for db in [repo.db(), repo.retired()] {
            leave_sidecars(&db, left);
            age_family(&db, 30);
        }
        leave_sidecars_of_seeds(&lab);

        let ran = match mode {
            "max-size" => lab.clean(&["--max-size", "1KB", "--force"]),
            "older-than" => lab.clean(&["--older-than", "5d", "--force"]),
            "project" => lab.clean(&["--project", repo.root.to_str().unwrap(), "--force"]),
            _ => lab.clean(&["--all", "--force"]),
        };

        assert_eq!(store_files(&repo), [""; 0], "{mode} {left:?}: {}", ran.text);
        assert!(ran.ok, "{mode} {left:?}: {}", ran.text);
    }
}

#[test]
fn max_size_leaves_no_sidecar_behind() {
    nothing_of_a_removed_store_stays("max-size");
}

#[test]
fn older_than_leaves_no_sidecar_behind() {
    nothing_of_a_removed_store_stays("older-than");
}

#[test]
fn project_leaves_no_sidecar_behind() {
    nothing_of_a_removed_store_stays("project");
}

#[test]
fn all_leaves_no_sidecar_behind() {
    nothing_of_a_removed_store_stays("all");
}

/// The usual state after an upgrade: a used old store beside a used current
/// one, together with views and seeds.
#[test]
fn a_used_retired_store_goes_and_the_used_current_store_beside_it_stays() {
    for left in [Left::Reader, Left::Unclean] {
        let lab = Lab::new();
        let repos = used_checkouts(&lab, left, &[30, 20]);
        let budget = (lab.bytes() + 1024).to_string();
        for repo in &repos {
            fs::copy(repo.db(), repo.retired()).unwrap();
            leave_sidecars(&repo.retired(), left);
            age_family(&repo.retired(), 40);
        }
        lab.clean(&["--max-size", &budget]);

        let ran = lab.clean(&["--max-size", &budget, "--force"]);

        for repo in &repos {
            assert_eq!(retired_left(repo), [""; 0], "{left:?}: {}", ran.text);
            assert_eq!(family(&repo.db()).len(), 3, "{left:?}: {}", ran.text);
        }
        assert!(ran.ok, "{left:?}: {}", ran.text);
    }
}

#[test]
fn dry_and_forced_runs_agree_on_used_stores() {
    let lab = Lab::new();
    let repos = used_checkouts(&lab, Left::Unclean, &[30, 10]);
    let expected = human(family_len(&repos[0].db()));
    let args = ["--older-than", "20d", "--force"];

    let dry = lab.clean(&args[..2]);
    let forced = lab.clean(&args);

    for ran in [&dry, &forced] {
        assert!(
            ran.text.contains(&expected),
            "both runs must state {expected}.\ndry: {}\nforced: {}",
            dry.text,
            forced.text
        );
    }
    assert_eq!(kept(&repos), [false, true], "{}", forced.text);
}

/// The current version holds a shared lock on `checkouts/<id>.v15.lease`
/// while it reads.
#[test]
fn a_current_store_with_a_live_reader_is_kept_until_it_is_free() {
    let lab = Lab::new();
    let repos = used_checkouts(&lab, Left::Reader, &[30, 30]);
    let held = hold(&repos[0].bucket.with_extension("v15.lease"), true);
    let clean = || lab.clean(&["--older-than", "5d", "--force"]);

    let ran = clean();
    assert_eq!(kept(&repos), [true, false], "{}", ran.text);
    assert!(ran.names(&repos[0].id, BUSY), "{}", ran.text);

    release(held);
    let ran = clean();
    assert_eq!(kept(&repos), [false, false], "{}", ran.text);
}

/// The newest file list may exist only in the WAL. Its seed rows are in use,
/// those of the list in the database file are not.
#[test]
fn seed_rows_that_only_the_wal_refers_to_survive() {
    let lab = Lab::new();
    let repo = lab.repo("alpha");
    without_checkpoint(&repo.db(), || {
        write_source(&repo.root, "alpha", 2);
        // The short wait only ends the attempt to empty the WAL sooner.
        let scan = impatient(&lab, &repo, &["scan"]);
        assert!(scan.ok, "{}", scan.text);
    });
    leave_sidecars_of_seeds(&lab);
    let current = listed_hash(&repo.db());
    let alone = lab.dir.path().join("database-only.db");
    fs::copy(repo.db(), &alone).unwrap();
    assert_ne!(
        listed_hash(&alone),
        current,
        "the new list is only in the WAL"
    );
    assert_eq!(lab.seed_rows("src/alpha.rs"), 2);

    let ran = lab.clean(&["--max-size", "1GB", "--force"]);

    assert_eq!(seed_hashes(&lab), hashes(&[&current]), "{}", ran.text);
}

// --- 8: a budget that is out of reach now ----------------------------------

/// Besides the lines for skipped entries and tidied lock files, the output says
/// that the budget is missed because of active work, and it does not blame
/// preserved files.
fn blames_active_work(ran: &Ran) -> bool {
    let text = ran.text.to_lowercase();
    let general: Vec<&str> = text
        .lines()
        .filter(|line| !line.starts_with("skipped") && !line.starts_with("cleared"))
        .collect();
    let says = |words: &[&str]| {
        general
            .iter()
            .any(|line| words.iter().any(|word| line.contains(word)))
    };
    says(&["--max-size", "budget"]) && says(BUSY) && !says(&["atlas"])
}

/// `used` adds views, seeds and sidecars, so that cleaning opens the stores.
fn removes_free_stores_beside_a_busy_retired_store(holder: &str, force: bool, used: bool) {
    let lab = Lab::new();
    let repos = if used {
        used_checkouts(&lab, Left::Reader, &[40, 30, 20, 10])
    } else {
        aged_checkouts(&lab)
    };
    let budget = lab.bytes() + 1024;
    plant_retired(&repos[2], 2 * budget as usize);
    if used {
        leave_sidecars(&repos[2].retired(), Left::Reader);
    }
    let limit = budget.to_string();
    let args = ["--max-size", &limit, "--force"];
    let clean = || lab.clean(&args[..if force { 3 } else { 2 }]);
    let held = hold_as_older_version(&lab, &repos[2], holder);
    let protected = listing(&repos[2].bucket);

    let ran = clean();
    let remaining = if force {
        [false, false, true, false]
    } else {
        [true; 4]
    };
    assert_eq!(kept(&repos), remaining, "{}", ran.text);
    assert_eq!(counted(&ran, "current"), Some(3), "{}", ran.text);
    assert_eq!(counted(&ran, "retired"), Some(0), "{}", ran.text);
    assert_eq!(listing(&repos[2].bucket), protected, "{}", ran.text);
    assert!(repos[2].retired().is_file(), "{}", ran.text);
    assert!(ran.names(&repos[2].id, BUSY), "{}", ran.text);
    assert!(blames_active_work(&ran), "{}", ran.text);
    assert!(!ran.ok, "the budget is missed: {}", ran.text);

    release(held);
    let ran = clean();
    assert_eq!(kept(&repos), remaining, "{}", ran.text);
    assert_eq!(counted(&ran, "retired"), Some(1), "{}", ran.text);
    assert_eq!(counted(&ran, "current"), Some(0), "{}", ran.text);
    assert_eq!(repos[2].retired().is_file(), !force, "{}", ran.text);
    if force {
        assert!(ran.ok, "{}", ran.text);
        assert_eq!(retired_left(&repos[2]), [""; 0], "{}", ran.text);
        assert!(lab.bytes() <= budget, "{}", ran.text);
    }
}

#[test]
fn dry_run_plans_free_stores_while_an_older_version_reads() {
    removes_free_stores_beside_a_busy_retired_store("reader", false, false);
}

#[test]
fn dry_run_plans_used_free_stores_while_an_older_version_reads() {
    removes_free_stores_beside_a_busy_retired_store("reader", false, true);
}

#[test]
fn forced_run_removes_free_stores_while_an_older_version_reads() {
    removes_free_stores_beside_a_busy_retired_store("reader", true, false);
}

#[test]
fn forced_run_removes_used_free_stores_while_an_older_version_reads() {
    removes_free_stores_beside_a_busy_retired_store("reader", true, true);
}

#[test]
fn dry_run_plans_free_stores_while_an_older_version_writes() {
    removes_free_stores_beside_a_busy_retired_store("writer", false, false);
}

#[test]
fn dry_run_plans_used_free_stores_while_an_older_version_writes() {
    removes_free_stores_beside_a_busy_retired_store("writer", false, true);
}

#[test]
fn forced_run_removes_free_stores_while_an_older_version_writes() {
    removes_free_stores_beside_a_busy_retired_store("writer", true, false);
}

#[test]
fn forced_run_removes_used_free_stores_while_an_older_version_writes() {
    removes_free_stores_beside_a_busy_retired_store("writer", true, true);
}

/// The busy old store fits into the budget if two current stores go.
fn a_reachable_budget_is_met_beside_a_busy_retired_store(holder: &str) {
    let lab = Lab::new();
    let repos = aged_checkouts(&lab);
    plant_retired(&repos[3], 100_000);
    let budget = lab.bytes() - repos[0].db_len() - repos[1].db_len() / 2;
    let limit = budget.to_string();
    let _held = hold_as_older_version(&lab, &repos[3], holder);

    let dry = lab.clean(&["--max-size", &limit]);
    let forced = lab.clean(&["--max-size", &limit, "--force"]);

    for ran in [&dry, &forced] {
        assert_eq!(counted(ran, "current"), Some(2), "{}", ran.text);
    }
    assert_eq!(kept(&repos), [false, false, true, true], "{}", forced.text);
    assert!(repos[3].retired().is_file(), "{}", forced.text);
    assert!(lab.bytes() <= budget, "{}", forced.text);
}

#[test]
fn a_reachable_budget_is_met_while_an_older_version_reads() {
    a_reachable_budget_is_met_beside_a_busy_retired_store("reader");
}

#[test]
fn a_reachable_budget_is_met_while_an_older_version_writes() {
    a_reachable_budget_is_met_beside_a_busy_retired_store("writer");
}

/// The same rule when a current store is what cannot be removed now.
#[test]
fn a_large_busy_current_store_stays_while_the_free_stores_go() {
    let lab = Lab::new();
    let repos = aged_checkouts(&lab);
    let budget = lab.bytes() + 1024;
    let large = sidecar(&repos[2].db(), ".corrupt");
    age(&put(large, 2 * budget as usize), 20);
    let limit = budget.to_string();
    let _held = hold(&bucket_lock(&lab, &repos[2].id), false);

    let protected = listing(&repos[2].bucket);
    let dry = lab.clean(&["--max-size", &limit]);
    assert_eq!(kept(&repos), [true; 4], "{}", dry.text);
    let forced = lab.clean(&["--max-size", &limit, "--force"]);

    assert_eq!(kept(&repos), [false, false, true, false], "{}", forced.text);
    assert_eq!(listing(&repos[2].bucket), protected, "{}", forced.text);
    for ran in [&dry, &forced] {
        assert_eq!(counted(ran, "current"), Some(3), "{}", ran.text);
        assert!(ran.names(&repos[2].id, BUSY), "{}", ran.text);
        assert!(blames_active_work(ran), "{}", ran.text);
        assert!(!ran.ok, "the size limit is missed: {}", ran.text);
    }
}

/// The same rule when the shared seed rows cannot be removed now.
#[test]
fn a_large_busy_seed_store_stays_while_the_free_stores_go() {
    let lab = Lab::new();
    let repos = used_checkouts(&lab, Left::Reader, &[40, 30, 20]);
    let budget = lab.bytes() + 1024;
    let padding = put(sidecar(&lab.seed_db(), ".corrupt"), 2 * budget as usize);
    let limit = budget.to_string();
    let seeds = lab.seed_db();
    let generation = seeds.parent().unwrap().file_name().unwrap();
    let lock = format!("blobs-{}.lock", generation.to_str().unwrap());
    let _held = hold(&lab.cache().join("locks").join(lock), false);
    let protected = seed_hashes(&lab);

    let dry = lab.clean(&["--max-size", &limit]);
    assert_eq!(kept(&repos), [true; 3], "{}", dry.text);
    let forced = lab.clean(&["--max-size", &limit, "--force"]);

    assert_eq!(kept(&repos), [false; 3], "{}", forced.text);
    assert_eq!(seed_hashes(&lab), protected, "{}", forced.text);
    assert_eq!(fs::metadata(padding).unwrap().len(), 2 * budget);
    for ran in [&dry, &forced] {
        assert_eq!(counted(ran, "current"), Some(3), "{}", ran.text);
        assert!(
            ran.names(generation.to_str().unwrap(), BUSY),
            "{}",
            ran.text
        );
        assert!(blames_active_work(ran), "{}", ran.text);
        assert!(!ran.ok, "the size limit is missed: {}", ran.text);
    }
}

// --- 9: seed rows of stores that stay --------------------------------------

/// One checkout with three seed rows: `old` is listed by the retired store,
/// `unused` by no store and `current` by the current store.
struct Seeded {
    lab: Lab,
    repo: Repo,
    old: String,
    unused: String,
    current: String,
}

fn seeded(retired_days: u64) -> Seeded {
    let lab = Lab::new();
    let repo = lab.repo("alpha");
    let aside = |revision: u32| lab.dir.path().join(format!("revision-{revision}.db"));
    fs::copy(repo.db(), aside(1)).unwrap();
    for revision in [2, 3] {
        write_source(&repo.root, "alpha", revision);
        lab.scan(&repo.root);
        fs::copy(repo.db(), aside(revision)).unwrap();
    }
    fs::copy(aside(1), repo.retired()).unwrap();
    age(&repo.retired(), retired_days);
    let [old, unused, current] = [1, 2, 3].map(|revision| listed_hash(&aside(revision)));
    assert_eq!(seed_hashes(&lab), hashes(&[&old, &unused, &current]));
    Seeded {
        lab,
        repo,
        old,
        unused,
        current,
    }
}

impl Seeded {
    /// The dry and then the forced run on the same cache.
    fn both(&self, mode: [&str; 2]) -> [Ran; 2] {
        let before = listing(&self.lab.cache());
        let dry = self.lab.clean(&mode);
        let after = listing(&self.lab.cache());
        for entry in &before {
            assert!(after.contains(entry), "the dry run changed {entry:?}");
        }
        [dry, self.lab.clean(&[mode[0], mode[1], "--force"])]
    }

    fn promises_and_removes(&self, mode: [&str; 2], rows: u64, left: &[&String]) {
        let [dry, forced] = self.both(mode);
        assert_eq!(seed_hashes(&self.lab), hashes(left), "{}", forced.text);
        for ran in [&dry, &forced] {
            assert_eq!(
                counted(ran, "orphaned"),
                Some(rows),
                "dry: {}\nforced: {}",
                dry.text,
                forced.text
            );
        }
    }
}

#[test]
fn a_fresh_retired_store_leaves_nothing_to_do() {
    let seeded = seeded(0);
    let removed = rusqlite::Connection::open(seeded.lab.seed_db())
        .unwrap()
        .execute(
            "DELETE FROM analyses WHERE content_hash = ?1",
            [&seeded.unused],
        )
        .unwrap();
    assert_eq!(removed, 1);
    let before = listing(&seeded.lab.cache());

    let [dry, forced] = seeded.both(["--older-than", "1d"]);

    assert_eq!(
        seed_hashes(&seeded.lab),
        hashes(&[&seeded.old, &seeded.current])
    );
    // Lock files are not cached data, and cleaning tidies them.
    let locks = seeded.lab.cache().join("locks");
    let after = listing(&seeded.lab.cache());
    for entry in before.iter().filter(|entry| !entry.0.starts_with(&locks)) {
        assert!(after.contains(entry), "{entry:?}: {}", forced.text);
    }
    for (name, ran) in [("dry", &dry), ("forced", &forced)] {
        assert_eq!(ran.code, Some(0), "{name}: {}", ran.text);
        assert_eq!(counted(ran, "orphaned"), Some(0), "{name}: {}", ran.text);
    }
}

#[test]
fn seed_rows_of_a_fresh_retired_store_are_not_promised() {
    let seeded = seeded(0);
    let left = [&seeded.old, &seeded.current];
    seeded.promises_and_removes(["--older-than", "1d"], 1, &left);
    assert!(seeded.repo.retired().is_file());
}

fn seed_rows_of_a_busy_retired_store_stay_until_it_is_free(holder: &str, mode: [&str; 2]) {
    let seeded = seeded(30);
    let held = hold_as_older_version(&seeded.lab, &seeded.repo, holder);
    seeded.promises_and_removes(mode, 1, &[&seeded.old, &seeded.current]);
    assert!(seeded.repo.retired().is_file());

    release(held);
    seeded.promises_and_removes(mode, 1, &[&seeded.current]);
    assert!(!seeded.repo.retired().exists());
    assert!(seeded.repo.db().is_file());
}

#[test]
fn older_than_keeps_seed_rows_while_an_older_version_reads() {
    seed_rows_of_a_busy_retired_store_stay_until_it_is_free("reader", ["--older-than", "5d"]);
}

#[test]
fn older_than_keeps_seed_rows_while_an_older_version_writes() {
    seed_rows_of_a_busy_retired_store_stay_until_it_is_free("writer", ["--older-than", "5d"]);
}

#[test]
fn max_size_keeps_seed_rows_while_an_older_version_reads() {
    seed_rows_of_a_busy_retired_store_stay_until_it_is_free("reader", ["--max-size", "1GB"]);
}

#[test]
fn max_size_keeps_seed_rows_while_an_older_version_writes() {
    seed_rows_of_a_busy_retired_store_stay_until_it_is_free("writer", ["--max-size", "1GB"]);
}

/// Nobody knows which rows the store needs, so all of them stay.
fn an_unreadable_store_that_stays_keeps_all_seed_rows(retired: bool) {
    let seeded = seeded(0);
    let db = if retired {
        seeded.repo.retired()
    } else {
        seeded.repo.db()
    };
    let damaged = vec![b'x'; 20_000];
    fs::write(&db, &damaged).unwrap();

    let [dry, forced] = seeded.both(["--older-than", "1d"]);

    assert_eq!(fs::read(&db).unwrap(), damaged, "{}", forced.text);
    assert_eq!(
        seed_hashes(&seeded.lab),
        hashes(&[&seeded.old, &seeded.unused, &seeded.current]),
        "{}",
        forced.text
    );
    for (name, ran) in [("dry", &dry), ("forced", &forced)] {
        assert!(
            ran.names(
                &seeded.repo.id,
                &[
                    "reference",
                    "verify",
                    "unreadable",
                    "cannot read",
                    "damaged"
                ]
            ),
            "the {name} run names the store and the cause: {}",
            ran.text
        );
        assert_eq!(counted(ran, "orphaned"), Some(0), "{name}: {}", ran.text);
    }
}

#[test]
fn an_unreadable_retired_store_that_stays_keeps_all_seed_rows() {
    an_unreadable_store_that_stays_keeps_all_seed_rows(true);
}

#[test]
fn an_unreadable_current_store_that_stays_keeps_all_seed_rows() {
    an_unreadable_store_that_stays_keeps_all_seed_rows(false);
}

/// A store that goes anyway need not be read, so its damage does not matter.
#[test]
fn an_unreadable_retired_store_that_goes_does_not_keep_seed_rows() {
    let seeded = seeded(30);
    fs::write(seeded.repo.retired(), vec![b'x'; 20_000]).unwrap();
    age(&seeded.repo.retired(), 30);
    seeded.promises_and_removes(["--older-than", "5d"], 2, &[&seeded.current]);
    assert!(!seeded.repo.retired().exists());
}

// --- 10: unreadable stores ---------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
enum Unreadable {
    Marker,
    Damaged,
}

/// Make a store unreadable without changing its date.
fn spoil(db: &Path, how: Unreadable) {
    let date = fs::metadata(db).unwrap().modified().unwrap();
    let changed = match how {
        Unreadable::Marker => put(sidecar(db, ".invalid"), 6),
        Unreadable::Damaged => put(db.to_path_buf(), fs::metadata(db).unwrap().len() as usize),
    };
    File::open(changed).unwrap().set_modified(date).unwrap();
}

/// The unreadable store is the newest, but readable ones are kept first.
/// `healthy` readable stores must go too.
fn the_newest_readable_stores_that_fit_stay(how: Unreadable, healthy: usize) {
    let lab = Lab::new();
    let repos = used_checkouts(&lab, Left::Reader, &[40, 30, 20, 1]);
    spoil(&repos[3].db(), how);
    let sizes: Vec<u64> = repos.iter().map(|repo| family_len(&repo.db())).collect();
    let budget = lab.bytes() - sizes[3] / 2 - sizes[..healthy].iter().sum::<u64>();
    let limit = budget.to_string();

    let dry = lab.clean(&["--max-size", &limit]);
    let forced = lab.clean(&["--max-size", &limit, "--force"]);

    let expected: Vec<bool> = (0..4).map(|i| i >= healthy && i != 3).collect();
    assert_eq!(kept(&repos), expected, "{}", forced.text);
    assert_eq!(
        counted(&dry, "current"),
        Some(1 + healthy as u64),
        "{}",
        dry.text
    );
    assert!(lab.bytes() <= budget, "{}", forced.text);
    assert!(forced.ok, "{}", forced.text);
}

#[test]
fn a_new_store_with_an_invalid_marker_goes_and_healthy_ones_stay() {
    the_newest_readable_stores_that_fit_stay(Unreadable::Marker, 0);
}

#[test]
fn a_new_damaged_store_goes_and_healthy_ones_stay() {
    the_newest_readable_stores_that_fit_stay(Unreadable::Damaged, 0);
}

#[test]
fn a_new_store_with_an_invalid_marker_and_the_oldest_healthy_one_go() {
    the_newest_readable_stores_that_fit_stay(Unreadable::Marker, 1);
}

#[test]
fn a_new_damaged_store_and_the_oldest_healthy_one_go() {
    the_newest_readable_stores_that_fit_stay(Unreadable::Damaged, 1);
}

/// Only the removal of a large unused seed row would meet the limit, and the
/// busy unreadable store does not allow it.
#[test]
fn a_busy_unreadable_store_keeps_seed_rows_while_free_stores_go() {
    for how in [Unreadable::Marker, Unreadable::Damaged] {
        let lab = Lab::new();
        let repos = used_checkouts(&lab, Left::Reader, &[40, 30, 20, 1]);
        spoil(&repos[3].db(), how);
        rusqlite::Connection::open(lab.seed_db())
            .unwrap()
            .execute(
                "INSERT INTO analyses SELECT 'unused', 'src/unused.rs', 'unused',
                 resolver_fingerprint, hex(zeroblob(1000000)) FROM analyses LIMIT 1",
                [],
            )
            .unwrap();
        let limit = (lab.bytes() - 1_000_000).to_string();
        let _held = hold(&bucket_lock(&lab, &repos[3].id), false);
        let protected = seed_hashes(&lab);

        let dry = lab.clean(&["--max-size", &limit]);
        assert_eq!(kept(&repos), [true; 4], "{how:?}: {}", dry.text);
        let forced = lab.clean(&["--max-size", &limit, "--force"]);

        assert_eq!(
            kept(&repos),
            [false, false, false, true],
            "{how:?}: {}",
            forced.text
        );
        assert_eq!(seed_hashes(&lab), protected, "{how:?}: {}", forced.text);
        for ran in [&dry, &forced] {
            assert_eq!(counted(ran, "current"), Some(3), "{how:?}: {}", ran.text);
            assert_eq!(counted(ran, "orphaned"), Some(0), "{how:?}: {}", ran.text);
            assert!(ran.names(&repos[3].id, BUSY), "{how:?}: {}", ran.text);
            assert!(blames_active_work(ran), "{how:?}: {}", ran.text);
            assert!(!ran.ok, "{how:?}: {}", ran.text);
        }
    }
}

#[test]
fn older_than_alone_keeps_a_recent_unreadable_store() {
    for how in [Unreadable::Marker, Unreadable::Damaged] {
        let lab = Lab::new();
        let repos = used_checkouts(&lab, Left::Reader, &[40, 2, 1]);
        spoil(&repos[2].db(), how);

        let dry = lab.clean(&["--older-than", "5d"]);
        let forced = lab.clean(&["--older-than", "5d", "--force"]);

        assert_eq!(
            kept(&repos),
            [false, true, true],
            "{how:?}: {}",
            forced.text
        );
        assert_eq!(counted(&dry, "current"), Some(1), "{how:?}: {}", dry.text);
    }
}

// --- 11: both limits ---------------------------------------------------------

#[test]
fn the_age_limit_applies_when_the_size_limit_is_out_of_reach() {
    let lab = Lab::new();
    let repos = used_checkouts(&lab, Left::Reader, &[40, 30, 3, 2]);
    let atlas = put(repos[2].bucket.join("context-atlas/big.md"), 900_000);
    let args = ["--older-than", "10d", "--max-size", "500KB", "--force"];

    let dry = lab.clean(&args[..4]);
    let forced = lab.clean(&args);

    assert_eq!(kept(&repos), [false, false, true, true], "{}", forced.text);
    assert_eq!(counted(&dry, "current"), Some(2), "{}", dry.text);
    assert!(atlas.is_file());
    assert!(!forced.ok, "the size limit is missed: {}", forced.text);
    for ran in [&dry, &forced] {
        assert!(ran.names("atlas", &[""]), "{}", ran.text);
    }
}

// --- 12: one large store does not cost the others ------------------------------

/// It can never stay, so no other store may go because of it.
#[test]
fn a_new_store_larger_than_the_limit_goes_alone() {
    let lab = Lab::new();
    let repos = used_checkouts(&lab, Left::Reader, &[40, 30, 20, 1]);
    age(&put(sidecar(&repos[3].db(), ".corrupt"), 800_000), 1);
    let args = ["--max-size", "600KB", "--force"];

    let dry = lab.clean(&args[..2]);
    let forced = lab.clean(&args);

    assert_eq!(kept(&repos), [true, true, true, false], "{}", forced.text);
    assert_eq!(counted(&dry, "current"), Some(1), "{}", dry.text);
    assert!(lab.bytes() <= 600_000, "{}", forced.text);
    assert!(forced.ok, "{}", forced.text);
}

/// The large store would fit alone, but not beside the newest one. The small
/// ones before it are not enough, and without it they can stay.
#[test]
fn a_large_store_goes_alone_when_that_is_enough() {
    let lab = Lab::new();
    let repos = used_checkouts(&lab, Left::Reader, &[40, 30, 20, 1]);
    let padding = [0, 0, 600_000, 100_000];
    age(&put(sidecar(&repos[2].db(), ".corrupt"), padding[2]), 20);
    age(&put(sidecar(&repos[3].db(), ".corrupt"), padding[3]), 1);
    let size = |index: usize| family_len(&repos[index].db()) + padding[index] as u64;
    let too_much = size(0) + size(1) + size(3) / 2;
    assert!(too_much < size(2));
    let budget = lab.bytes() - too_much;
    let limit = budget.to_string();

    let dry = lab.clean(&["--max-size", &limit]);
    let forced = lab.clean(&["--max-size", &limit, "--force"]);

    assert_eq!(kept(&repos), [true, true, false, true], "{}", forced.text);
    assert_eq!(counted(&dry, "current"), Some(1), "{}", dry.text);
    assert!(lab.bytes() <= budget, "{}", forced.text);
    assert!(forced.ok, "{}", forced.text);
}

/// An unreadable store comes last, but it stays if it fits. All seed rows stay
/// with it, also the one of the store that goes.
#[test]
fn an_unreadable_store_that_fits_stays_when_a_large_one_goes() {
    for how in [Unreadable::Marker, Unreadable::Damaged] {
        let lab = Lab::new();
        let repos = used_checkouts(&lab, Left::Reader, &[40, 30, 20, 1]);
        let padding = 1_000_000;
        age(&put(sidecar(&repos[2].db(), ".corrupt"), padding), 20);
        let sizes: Vec<u64> = repos.iter().map(|repo| family_len(&repo.db())).collect();
        spoil(&repos[3].db(), how);
        let seeds = seed_hashes(&lab);
        let too_much = sizes[0] + sizes[1] + sizes[3] + 100_000;
        assert!(too_much < sizes[2] + padding as u64);
        let budget = lab.bytes() - too_much;
        let limit = budget.to_string();

        let dry = lab.clean(&["--max-size", &limit]);
        let forced = lab.clean(&["--max-size", &limit, "--force"]);

        let expected = [true, true, false, true];
        assert_eq!(kept(&repos), expected, "{how:?}: {}", forced.text);
        assert_eq!(counted(&dry, "current"), Some(1), "{how:?}: {}", dry.text);
        assert_eq!(seed_hashes(&lab), seeds, "{how:?}: {}", forced.text);
        assert!(lab.bytes() <= budget, "{how:?}: {}", forced.text);
    }
}

/// The newest store fits into the limit, but not beside the preserved files.
#[test]
fn a_new_store_that_does_not_fit_beside_preserved_files_goes_alone() {
    let lab = Lab::new();
    let repos = used_checkouts(&lab, Left::Reader, &[40, 30, 20, 1]);
    let padding = 400_000;
    age(&put(sidecar(&repos[3].db(), ".corrupt"), padding), 1);
    let atlas = put(repos[0].bucket.join("context-atlas/keep.md"), 300_000);
    let budget = lab.bytes() - 300_000;
    assert!(family_len(&repos[3].db()) + (padding as u64) < budget);

    only_the_newest_goes(&lab, &repos, budget);

    assert!(atlas.is_file());
}

/// The newest store is small, but the shared row that only it needs is not.
#[test]
fn a_new_store_that_does_not_fit_with_its_seed_rows_goes_alone() {
    let lab = Lab::new();
    let repos = used_checkouts(&lab, Left::Reader, &[40, 30, 20, 1]);
    enlarge_seed_row(&lab, &repos[3]);
    let budget = lab.bytes() - 500_000;
    let stores: u64 = repos.iter().map(|repo| family_len(&repo.db())).sum();
    assert!(stores < budget);

    only_the_newest_goes(&lab, &repos, budget);
}

fn only_the_newest_goes(lab: &Lab, repos: &[Repo], budget: u64) {
    let limit = budget.to_string();
    let dry = lab.clean(&["--max-size", &limit]);
    let forced = lab.clean(&["--max-size", &limit, "--force"]);

    assert_eq!(kept(repos), [true, true, true, false], "{}", forced.text);
    assert_eq!(counted(&dry, "current"), Some(1), "{}", dry.text);
    assert!(lab.bytes() <= budget, "{}", forced.text);
    assert!(forced.ok, "{}", forced.text);
}

/// Give the only seed row of this checkout a payload of 1 MB.
fn enlarge_seed_row(lab: &Lab, repo: &Repo) {
    let name = repo.root.file_name().unwrap().to_str().unwrap();
    let changed = rusqlite::Connection::open(lab.seed_db())
        .unwrap()
        .execute(
            "UPDATE analyses SET payload_json = hex(zeroblob(500000)) WHERE rel_path = ?1",
            [format!("src/{name}.rs")],
        )
        .unwrap();
    assert_eq!(changed, 1);
}

/// Two stores need the same large shared row. Whichever is kept second adds
/// only its own files and fits, also if the first one stays because it is busy.
#[test]
fn a_seed_row_that_stays_for_a_busy_store_counts_once() {
    a_shared_seed_row_counts_once(true);
}

#[test]
fn a_seed_row_that_stays_for_a_kept_store_counts_once() {
    a_shared_seed_row_counts_once(false);
}

fn a_shared_seed_row_counts_once(busy: bool) {
    let lab = Lab::new();
    let repos = used_checkouts(&lab, Left::Reader, &[40, 30, 20, 1]);
    enlarge_seed_row(&lab, &repos[1]);
    let newest = rusqlite::Connection::open(repos[3].db()).unwrap();
    newest
        .execute("ATTACH ?1 AS other", [repos[1].db().to_str().unwrap()])
        .unwrap();
    newest
        .execute("INSERT INTO files SELECT * FROM other.files", [])
        .unwrap();
    drop(newest);
    for (repo, days) in [(&repos[1], 30), (&repos[3], 1)] {
        leave_sidecars(&repo.db(), Left::Reader);
        age_family(&repo.db(), days);
    }
    let _held = busy.then(|| hold(&bucket_lock(&lab, &repos[1].id), false));
    let budget = lab.bytes() - family_len(&repos[0].db()) / 2;
    let limit = budget.to_string();

    let dry = lab.clean(&["--max-size", &limit]);
    let forced = lab.clean(&["--max-size", &limit, "--force"]);

    assert_eq!(kept(&repos), [false, true, true, true], "{}", forced.text);
    assert_eq!(counted(&dry, "current"), Some(1), "{}", dry.text);
    assert!(lab.bytes() <= budget, "{}", forced.text);
}

// --- seed rows of different sizes --------------------------------------------

/// Four healthy stores with one small seed row each. `change` edits the rows.
fn with_seed_rows(change: &str) -> (Lab, Vec<Repo>) {
    let lab = Lab::new();
    let repos = used_checkouts(&lab, Left::Reader, &[40, 30, 20, 10]);
    let changed = rusqlite::Connection::open(lab.seed_db())
        .unwrap()
        .execute(change, [])
        .unwrap();
    assert_eq!(changed, 1);
    (lab, repos)
}

/// The removal of one large unused row is enough.
#[test]
fn a_large_unused_seed_row_does_not_cost_current_stores() {
    let (lab, repos) = with_seed_rows(
        "INSERT INTO analyses SELECT 'unused', 'src/unused.rs', 'unused',
         resolver_fingerprint, hex(zeroblob(500000)) FROM analyses LIMIT 1",
    );
    let budget = lab.bytes() - 500_000;

    let ran = lab.clean(&["--max-size", &budget.to_string(), "--force"]);

    assert_eq!(kept(&repos), [true; 4], "{}", ran.text);
    assert!(lab.bytes() <= budget, "{}", ran.text);
}

/// The large row belongs to a busy store, so the others cannot free it.
#[test]
fn a_large_seed_row_in_use_stays_while_the_free_stores_go() {
    let (lab, repos) = with_seed_rows(
        "UPDATE analyses SET payload_json = hex(zeroblob(500000))
         WHERE rel_path = 'src/four.rs'",
    );
    let busy = repos
        .iter()
        .position(|repo| repo.root.ends_with("four"))
        .unwrap();
    let protected = listed_hash(&repos[busy].db());
    let _held = hold(&bucket_lock(&lab, &repos[busy].id), false);
    let others: u64 = (0..4)
        .filter(|&index| index != busy)
        .map(|index| family_len(&repos[index].db()))
        .sum();
    let limit = (lab.bytes() - others - 300_000).to_string();

    let dry = lab.clean(&["--max-size", &limit]);
    assert_eq!(kept(&repos), [true; 4], "{}", dry.text);
    let forced = lab.clean(&["--max-size", &limit, "--force"]);

    let expected: Vec<_> = (0..repos.len()).map(|index| index == busy).collect();
    assert_eq!(kept(&repos), expected, "{}", forced.text);
    assert_eq!(
        seed_hashes(&lab),
        BTreeSet::from([protected]),
        "{}",
        forced.text
    );
    for ran in [&dry, &forced] {
        assert_eq!(counted(ran, "current"), Some(3), "{}", ran.text);
        assert_eq!(counted(ran, "orphaned"), Some(3), "{}", ran.text);
        assert!(ran.names(&repos[busy].id, BUSY), "{}", ran.text);
        assert!(blames_active_work(ran), "{}", ran.text);
        assert!(!ran.ok, "the size limit is missed: {}", ran.text);
    }
}

// --- the rule itself, on random caches ---------------------------------------
//
// `Case` describes a small cache, `Built` is that cache on disk. What has to
// happen is computed here from the sizes on disk and a model of the seed store,
// and compared with what the program did. A failing case is reduced first.
//
// More cases:  LOCT_TEST_CASES=5000 cargo test --test cache_clean_contract random
// One case:    LOCT_TEST_SEED=<seed> LOCT_TEST_CASES=1 ...

/// The program estimates the size of the seed store after cleaning. No budget
/// is closer than this to a size at which the expected result changes.
const ESTIMATE_SLACK: u64 = 24 * 1024;

struct Random(u64);

impl Random {
    /// SplitMix64.
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, end: usize) -> usize {
        (self.next() % end as u64) as usize
    }

    fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }

    fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.below(from.len())]
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Held {
    /// Writer and reader of the current version.
    Lock,
    Lease,
    /// Writer and reader of version 0.17.4.
    OldLock,
    OldLease,
}

#[derive(Clone, Debug)]
struct Store {
    /// Even, so that an odd `--older-than` never meets it exactly.
    days: u64,
    padding: usize,
    /// Indexes into `Case::rows`.
    rows: Vec<usize>,
    unreadable: Option<Unreadable>,
    sidecars: bool,
}

#[derive(Clone, Debug)]
struct Bucket {
    current: Option<Store>,
    retired: Option<Store>,
    held: Option<Held>,
    preserved: usize,
}

#[derive(Clone, Debug)]
struct Case {
    buckets: Vec<Bucket>,
    /// Payload size of each seed row.
    rows: Vec<usize>,
    seeds_busy: bool,
    older_than: Option<u64>,
    /// Which gap between two relevant sizes, and where in it (percent).
    budget: Option<(usize, u64)>,
}

impl Case {
    fn random(seed: u64, uneven_rows: bool) -> Self {
        let mut random = Random(seed);
        let r = &mut random;
        let even = r.pick(&[4_000, 8_000, 16_000, 32_000]);
        let rows: Vec<usize> = (0..1 + r.below(8))
            .map(|_| match uneven_rows {
                true => r.pick(&[100, 3_000, 20_000, 150_000, 400_000]),
                false => even,
            })
            .collect();
        let mut days: Vec<u64> = (1..=20).map(|day| day * 2).collect();
        let mut store = |r: &mut Random, retired: bool| Store {
            days: days.swap_remove(r.below(days.len())),
            padding: r.pick(&[0, 30_000, 90_000, 200_000, 500_000]),
            rows: (0..rows.len()).filter(|_| r.one_in(3)).collect(),
            unreadable: match r.below(8) {
                0 => Some(Unreadable::Damaged),
                1 if !retired => Some(Unreadable::Marker),
                _ => None,
            },
            sidecars: !r.one_in(3),
        };
        let most = r.pick(&[4, 4, 4, 8]);
        let buckets = (0..2 + r.below(most))
            .map(|_| {
                let retired = r.one_in(3).then(|| store(r, true));
                let current = (retired.is_none() || !r.one_in(4)).then(|| store(r, false));
                let mut held = vec![Held::Lock, Held::Lease];
                if retired.is_some() {
                    held.extend([Held::OldLock, Held::OldLease]);
                }
                Bucket {
                    current,
                    retired,
                    held: r.one_in(4).then(|| r.pick(&held)),
                    preserved: if r.one_in(3) {
                        r.pick(&[10, 50_000, 400_000])
                    } else {
                        0
                    },
                }
            })
            .collect();
        let limits = r.below(6);
        Self {
            buckets,
            rows,
            seeds_busy: r.one_in(6),
            older_than: (limits < 2).then(|| r.pick(&[5, 11, 21, 31])),
            budget: (limits > 0).then(|| (r.below(100), r.below(100) as u64)),
        }
    }

    /// Slightly smaller cases, for the reduction of a failure.
    fn simpler(&self) -> Vec<Case> {
        let mut all = Vec::new();
        let mut add = |change: &dyn Fn(&mut Case)| {
            let mut case = self.clone();
            change(&mut case);
            let filled = |bucket: &Bucket| bucket.current.is_some() || bucket.retired.is_some();
            if !case.buckets.is_empty()
                && !case.rows.is_empty()
                && case.buckets.iter().all(filled)
                && (case.budget.is_some() || case.older_than.is_some())
                && format!("{case:?}") != format!("{self:?}")
            {
                all.push(case);
            }
        };
        add(&|case| case.older_than = None);
        add(&|case| case.budget = None);
        add(&|case| case.seeds_busy = false);
        for i in 0..self.buckets.len() {
            add(&|case| drop(case.buckets.remove(i)));
            add(&|case| case.buckets[i].held = None);
            add(&|case| case.buckets[i].retired = None);
            add(&|case| case.buckets[i].current = None);
            add(&|case| case.buckets[i].preserved = 0);
            let stores: [fn(&mut Bucket) -> &mut Option<Store>; 2] =
                [|bucket| &mut bucket.current, |bucket| &mut bucket.retired];
            for store in stores {
                let edit = |case: &mut Case, change: &dyn Fn(&mut Store)| {
                    if let Some(store) = store(&mut case.buckets[i]) {
                        change(store);
                    }
                };
                add(&|case| edit(case, &|store| store.unreadable = None));
                add(&|case| edit(case, &|store| store.sidecars = false));
                add(&|case| edit(case, &|store| store.padding = 0));
                add(&|case| edit(case, &|store| store.rows.clear()));
            }
        }
        for row in 0..self.rows.len() {
            add(&|case| {
                case.rows.remove(row);
                for bucket in &mut case.buckets {
                    for store in [&mut bucket.current, &mut bucket.retired] {
                        for store in store.iter_mut() {
                            store.rows.retain(|other| *other != row);
                            for other in store.rows.iter_mut().filter(|other| **other > row) {
                                *other -= 1;
                            }
                        }
                    }
                }
            });
        }
        // The sizes change with the case, and with them the useful budgets.
        let gaps = all
            .iter()
            .filter(|case| case.budget.is_some())
            .flat_map(|case| {
                (0..12).map(|gap| Case {
                    budget: Some((gap, 50)),
                    ..case.clone()
                })
            });
        let gaps: Vec<Case> = gaps.collect();
        all.extend(gaps);
        all
    }
}

/// Files of a real scan, as the base for all stores.
struct Template {
    store: Vec<u8>,
    seeds: Vec<u8>,
    generation: String,
}

static TEMPLATE: LazyLock<Template> = LazyLock::new(|| {
    let lab = Lab::new();
    let repo = lab.repo("alpha");
    let seeds = lab.seed_db();
    let generation = seeds.parent().unwrap().file_name().unwrap();
    Template {
        generation: generation.to_str().unwrap().to_owned(),
        store: fs::read(repo.db()).unwrap(),
        seeds: fs::read(&seeds).unwrap(),
    }
});

fn row_path(row: usize) -> String {
    format!("src/file_{row}.rs")
}

fn fill_seeds(connection: &rusqlite::Connection, rows: impl Iterator<Item = (usize, usize)>) {
    for (row, size) in rows {
        connection
            .execute(
                "INSERT INTO analyses VALUES (?1, ?2, ?1, 'resolver', ?3)",
                (format!("hash-{row}"), row_path(row), "x".repeat(size)),
            )
            .unwrap();
    }
}

/// Write `bytes` as a database and change it without waiting for the disk.
fn write_db(path: &Path, bytes: &[u8], change: impl FnOnce(&rusqlite::Connection)) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
    let connection = rusqlite::Connection::open(path).unwrap();
    connection
        .execute_batch("PRAGMA synchronous = OFF; BEGIN")
        .unwrap();
    change(&connection);
    connection.execute_batch("COMMIT; VACUUM").unwrap();
    drop(connection);
    assert_eq!(family(path).len(), 1, "closing removes the sidecars");
}

struct Built<'a> {
    case: &'a Case,
    lab: Lab,
    total: u64,
    seeds: u64,
    /// Sizes of the current and the retired store in each bucket.
    current: Vec<u64>,
    retired: Vec<u64>,
    /// Sizes from the model of the seed store, by the rows that stay.
    model: RefCell<BTreeMap<BTreeSet<usize>, u64>>,
    _held: Vec<File>,
}

impl<'a> Built<'a> {
    fn new(case: &'a Case) -> Self {
        let lab = Lab::new();
        let seeds = lab
            .cache()
            .join("blobs")
            .join(&TEMPLATE.generation)
            .join("analyses.db");
        write_db(&seeds, &TEMPLATE.seeds, |connection| {
            connection.execute("DELETE FROM analyses", []).unwrap();
            fill_seeds(connection, case.rows.iter().copied().enumerate());
        });
        let mut held = Vec::new();
        for (index, bucket) in case.buckets.iter().enumerate() {
            let id = bucket_id(index);
            let dir = lab.cache().join("checkouts").join(&id);
            for (store, name) in [
                (&bucket.current, SNAPSHOT_DB_FILE),
                (&bucket.retired, RETIRED_DB),
            ] {
                if let Some(store) = store {
                    write_store(&dir.join(name), store);
                }
            }
            if bucket.preserved > 0 {
                put(dir.join("context-atlas/keep.md"), bucket.preserved);
                put(dir.join("notes.txt"), 10);
            }
            let locks = lab.cache().join("locks");
            held.extend(bucket.held.map(|kind| match kind {
                Held::Lock => hold(&bucket_lock(&lab, &id), false),
                Held::Lease => hold(&dir.with_extension("v15.lease"), true),
                Held::OldLock => hold(&locks.join(format!("{id}.lock")), false),
                Held::OldLease => hold(&dir.with_extension("lease"), true),
            }));
        }
        if case.seeds_busy {
            let name = format!("blobs-{}.lock", TEMPLATE.generation);
            held.push(hold(&lab.cache().join("locks").join(name), false));
        }
        let mut built = Self {
            case,
            total: lab.bytes(),
            seeds: tree_bytes(&lab.cache().join("blobs")),
            lab,
            current: Vec::new(),
            retired: Vec::new(),
            model: RefCell::default(),
            _held: held,
        };
        let sizes = |name: &str| -> Vec<u64> {
            (0..case.buckets.len())
                .map(|index| built.files(index, name).iter().map(|file| file.1).sum())
                .collect()
        };
        (built.current, built.retired) = (sizes(SNAPSHOT_DB_FILE), sizes(RETIRED_DB));
        built
    }

    /// The files of one store with their sizes.
    fn files(&self, index: usize, name: &str) -> Vec<(PathBuf, u64)> {
        let dir = self.lab.cache().join("checkouts").join(bucket_id(index));
        listing_of_dir(&dir)
            .into_iter()
            .filter(|(path, _)| {
                path.file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .starts_with(name)
            })
            .collect()
    }

    /// With a size limit cleaning tries every retired store. A version 0.17.4
    /// that uses one makes the whole bucket busy.
    fn bucket_busy(&self, index: usize) -> bool {
        match self.case.buckets[index].held {
            Some(Held::Lock) => true,
            Some(Held::OldLock | Held::OldLease) => self.wants_retired(index),
            _ => false,
        }
    }

    fn expired(&self, store: &Store) -> bool {
        self.case.older_than.is_some_and(|days| store.days > days)
    }

    fn wants_retired(&self, index: usize) -> bool {
        let retired = self.case.buckets[index].retired.as_ref();
        retired.is_some_and(|store| self.case.budget.is_some() || self.expired(store))
    }

    fn retired_goes(&self, index: usize) -> bool {
        self.wants_retired(index) && !self.bucket_busy(index)
    }

    fn removable(&self) -> Vec<usize> {
        (0..self.case.buckets.len())
            .filter(|&index| {
                let bucket = &self.case.buckets[index];
                bucket.current.is_some()
                    && !self.bucket_busy(index)
                    && bucket.held != Some(Held::Lease)
            })
            .collect()
    }

    /// Removable stores past the age limit, and the others in the order in which
    /// they may stay: readable before unreadable, then from the newest.
    fn by_age(&self) -> (BTreeSet<usize>, Vec<usize>) {
        let store = |index: usize| self.case.buckets[index].current.as_ref().unwrap();
        let (past_age, mut others): (Vec<_>, Vec<_>) = self
            .removable()
            .into_iter()
            .partition(|&index| self.expired(store(index)));
        others.sort_by_key(|&index| (store(index).unreadable.is_some(), store(index).days));
        (past_age.into_iter().collect(), others)
    }

    /// The current stores that have to go for this budget, and every size of
    /// the cache that this depends on.
    fn plan(&self, budget: Option<u64>) -> (BTreeSet<usize>, Vec<u64>) {
        let (past_age, others) = self.by_age();
        let Some(budget) = budget else {
            return (past_age, Vec::new());
        };
        let mut removed: BTreeSet<usize> = self.removable().into_iter().collect();
        let (base, minimum) = (self.bytes_after(&past_age), self.bytes_after(&removed));
        let mut sizes = vec![base, minimum];
        if base <= budget {
            return (past_age, sizes);
        }
        if minimum > budget {
            let plan = if self.case.older_than.is_none() {
                removed
            } else {
                past_age
            };
            return (plan, sizes);
        }
        for index in others {
            removed.remove(&index);
            let size = self.bytes_after(&removed);
            sizes.push(size);
            if size > budget {
                removed.insert(index);
            }
        }
        (removed, sizes)
    }

    /// Seed rows in use once these current stores and all free retired ones are
    /// gone, or `None` if a store that stays cannot tell.
    fn live_rows(&self, removed: &BTreeSet<usize>) -> Option<BTreeSet<usize>> {
        let mut live = BTreeSet::new();
        for (index, bucket) in self.case.buckets.iter().enumerate() {
            let current = bucket
                .current
                .as_ref()
                .filter(|_| !removed.contains(&index));
            let retired = bucket
                .retired
                .as_ref()
                .filter(|_| !self.retired_goes(index));
            for store in current.into_iter().chain(retired) {
                if store.unreadable.is_some() {
                    return None;
                }
                live.extend(store.rows.iter().copied());
            }
        }
        Some(live)
    }

    fn seeds_after(&self, removed: &BTreeSet<usize>) -> u64 {
        match self.live_rows(removed) {
            _ if self.case.seeds_busy => self.seeds,
            None => self.seeds,
            Some(live) if live.is_empty() => 0,
            Some(live) if live.len() == self.case.rows.len() => self.seeds,
            Some(live) => {
                if let Some(size) = self.model.borrow().get(&live) {
                    return *size;
                }
                // What SQLite needs for these rows alone.
                let model = rusqlite::Connection::open_in_memory().unwrap();
                seed_schema(&model);
                fill_seeds(&model, live.iter().map(|&row| (row, self.case.rows[row])));
                model.execute_batch("VACUUM").unwrap();
                let pragma = |name: &str| -> u64 {
                    model
                        .query_row(&format!("PRAGMA {name}"), [], |row| row.get::<_, i64>(0))
                        .unwrap() as u64
                };
                let size = pragma("page_count") * pragma("page_size");
                self.model.borrow_mut().insert(live, size);
                size
            }
        }
    }

    fn bytes_after(&self, removed: &BTreeSet<usize>) -> u64 {
        let retired: u64 = (0..self.retired.len())
            .filter(|&index| self.retired_goes(index))
            .map(|index| self.retired[index])
            .sum();
        let current: u64 = removed.iter().map(|&index| self.current[index]).sum();
        self.total - retired - current - (self.seeds - self.seeds_after(removed))
    }

    /// The budget in bytes, away from every size that changes the result. It
    /// decides itself which sizes matter, so a candidate is checked with its own.
    fn budget(&self) -> Option<u64> {
        let (gap, percent) = self.case.budget?;
        let (past_age, others) = self.by_age();
        let mut sizes: Vec<u64> = (0..=others.len())
            .map(|stay| {
                let gone = past_age.iter().chain(&others[stay..]);
                self.bytes_after(&gone.copied().collect())
            })
            .collect();
        sizes.extend([0, self.total]);
        sizes.sort();
        let mut gaps: Vec<_> = sizes.windows(2).map(|pair| (pair[0], pair[1])).collect();
        // Also where one store does not fit beside those before it, but a later
        // and smaller one does.
        for at in 0..others.len() {
            let with = |index: usize| {
                let stay = [&others[..at], &[index]].concat();
                let gone = self.removable().into_iter();
                self.bytes_after(&gone.filter(|index| !stay.contains(index)).collect())
            };
            let large = with(others[at]);
            let smaller = others[at + 1..].iter().map(|&index| with(index));
            gaps.extend(
                smaller
                    .filter(|&size| size < large)
                    .map(|size| (size, large)),
            );
        }
        let clear = |budget: u64| {
            let (_, sizes) = self.plan(Some(budget));
            sizes
                .iter()
                .all(|size| size.abs_diff(budget) >= ESTIMATE_SLACK)
        };
        let candidates = (0..gaps.len() * 5).map(|turn| {
            let (low, high) = gaps[(gap + turn / 5) % gaps.len()];
            low + (high - low) * ((percent + 20 * (turn as u64 % 5)) % 100) / 100
        });
        let mut candidates = candidates.filter(|&budget| budget > 0 && clear(budget));
        Some(
            candidates
                .next()
                .unwrap_or(self.total + 10 * ESTIMATE_SLACK),
        )
    }
}

/// The tables of a real seed store, without rows.
fn seed_schema(model: &rusqlite::Connection) {
    static SCHEMA: LazyLock<(i64, Vec<String>)> = LazyLock::new(|| {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("seeds.db");
        fs::write(&path, &TEMPLATE.seeds).unwrap();
        let open = rusqlite::Connection::open(&path).unwrap();
        let page = open.query_row("PRAGMA page_size", [], |row| row.get(0));
        let mut tables = open
            .prepare("SELECT sql FROM sqlite_master WHERE sql IS NOT NULL ORDER BY rowid")
            .unwrap();
        let tables = tables.query_map([], |row| row.get(0)).unwrap();
        (page.unwrap(), tables.map(|sql| sql.unwrap()).collect())
    });
    let (page, tables) = &*SCHEMA;
    model
        .execute_batch(&format!("PRAGMA page_size = {page}; {}", tables.join(";")))
        .unwrap();
}

fn bucket_id(index: usize) -> String {
    // The directory order is not the order of the ages.
    format!(
        "{:016x}",
        (index as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15)
    )
}

fn listing_of_dir(dir: &Path) -> Vec<(PathBuf, u64)> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .map(|entry| entry.unwrap())
        .map(|entry| (entry.path(), entry.metadata().unwrap()))
        .filter(|(_, meta)| meta.is_file())
        .map(|(path, meta)| (path, meta.len()))
        .collect()
}

fn write_store(db: &Path, store: &Store) {
    write_db(db, &TEMPLATE.store, |connection| {
        connection.execute("DELETE FROM files", []).unwrap();
        let mut insert = connection
            .prepare("INSERT INTO files VALUES (?1, ?2, ?3, ?4)")
            .unwrap();
        for &row in &store.rows {
            insert
                .execute((row_path(row), row as i64, format!("hash-{row}"), "{}"))
                .unwrap();
        }
        // A row without a hash refers to no seed row.
        insert
            .execute(("padding", 1_000, "", "x".repeat(store.padding)))
            .unwrap();
    });
    if store.sidecars {
        leave_sidecars(db, Left::Reader);
    }
    age_family(db, store.days);
    if let Some(how) = store.unreadable {
        spoil(db, how);
    }
}

/// What the random cases covered, so that a pass is not empty.
#[derive(Default)]
struct Coverage(BTreeMap<&'static str, usize>);

impl Coverage {
    fn note(&mut self, what: &'static str, when: bool) {
        *self.0.entry(what).or_default() += usize::from(when);
    }
}

fn check_case(case: &Case, coverage: &mut Coverage) -> Result<(), String> {
    let built = Built::new(case);
    let lab = &built.lab;
    let budget = built.budget();
    let (past_age, others) = built.by_age();
    let (planned, _) = built.plan(budget);
    let removable = built.removable();
    let every_subset = |test: &dyn Fn(u64) -> bool| {
        (0u32..1 << removable.len()).any(|bits| {
            let chosen = removable.iter().enumerate();
            let removed = chosen.filter(|(at, _)| bits & (1 << at) != 0);
            test(built.bytes_after(&removed.map(|(_, &index)| index).collect()))
        })
    };
    let reachable = budget.is_none_or(|budget| every_subset(&|bytes| bytes <= budget));

    let mut args: Vec<String> = Vec::new();
    if let Some(days) = case.older_than {
        args.extend(["--older-than".into(), format!("{days}d")]);
    }
    if let Some(budget) = budget {
        args.extend(["--max-size".into(), budget.to_string()]);
    }
    let mut args: Vec<&str> = args.iter().map(String::as_str).collect();
    let stores_before = listing(&lab.cache().join("checkouts"));
    let dry = lab.clean(&args);
    let after_dry = listing(&lab.cache().join("checkouts"));
    args.push("--force");
    let forced = lab.clean(&args);

    let buckets = 0..case.buckets.len();
    let gone = |name: &str, had: &dyn Fn(&Bucket) -> bool| -> BTreeSet<usize> {
        buckets
            .clone()
            .filter(|&index| had(&case.buckets[index]) && built.files(index, name).is_empty())
            .collect()
    };
    let removed = gone(SNAPSHOT_DB_FILE, &|bucket| bucket.current.is_some());
    let retired = gone(RETIRED_DB, &|bucket| bucket.retired.is_some());
    let bytes = lab.bytes();
    let seeds = lab
        .cache()
        .join("blobs")
        .join(&TEMPLATE.generation)
        .join("analyses.db");
    let rows: BTreeSet<String> = if seeds.exists() {
        seed_hashes(lab)
    } else {
        BTreeSet::new()
    };

    let mut wrong: Vec<String> = Vec::new();
    let mut must = |holds: bool, rule: String| {
        if !holds {
            wrong.push(rule);
        }
    };

    // Without a size limit nothing tells whether a bucket is busy because of a
    // recent old store, so its current store may go or stay.
    let unclear = |index: &usize| {
        budget.is_none()
            && matches!(
                case.buckets[*index].held,
                Some(Held::OldLock | Held::OldLease)
            )
    };
    let base_fits = budget.is_none_or(|budget| built.bytes_after(&past_age) <= budget);
    if !reachable && case.older_than.is_none() {
        let expected = removable.into_iter().collect::<BTreeSet<_>>();
        must(
            removed == expected,
            format!(
                "(a) a size limit out of reach removes all free indexes: expected {expected:?}"
            ),
        );
        for ran in [&dry, &forced] {
            must(
                ran.text.contains("Cannot meet --max-size"),
                "(a) the run reports the unreachable quota".into(),
            );
        }
    } else if !reachable || base_fits {
        let differ = past_age.symmetric_difference(&removed);
        must(
            differ.filter(|index| !unclear(index)).count() == 0,
            format!("(a) only current stores past the age limit go: expected {past_age:?}"),
        );
    } else {
        let budget = budget.unwrap();
        must(
            bytes <= budget,
            format!("(b) the budget is met: {bytes} bytes are left"),
        );
        must(
            removed == planned,
            format!("(b) the newest that fit stay: expected to go {planned:?}"),
        );
        // This holds for any order in which stores are kept.
        for index in removed.difference(&past_age) {
            let store = case.buckets[*index].current.as_ref().unwrap();
            let mut fewer = removed.clone();
            fewer.remove(index);
            must(
                store.unreadable.is_some() || built.bytes_after(&fewer) > budget,
                format!("(b) no store goes without need: {index} could have stayed"),
            );
        }
    }
    let expected_retired: BTreeSet<usize> = buckets
        .clone()
        .filter(|&index| built.retired_goes(index))
        .collect();
    must(
        retired == expected_retired,
        format!("free retired stores go: expected {expected_retired:?}, gone {retired:?}"),
    );

    // (c) The sizes tell which stores the dry run means.
    let lost = |of: &BTreeSet<usize>, sizes: &[u64]| -> u64 { of.iter().map(|&i| sizes[i]).sum() };
    let same = stores_before.iter().all(|entry| after_dry.contains(entry));
    must(same, "(c) the dry run changes nothing".into());
    for (name, ran) in [("dry", &dry), ("forced", &forced)] {
        let counts = [
            ("current", removed.len(), lost(&removed, &built.current)),
            ("retired", retired.len(), lost(&retired, &built.retired)),
            ("orphaned", case.rows.len() - rows.len(), 0),
        ];
        for (what, count, size) in counts {
            must(
                counted(ran, what) == Some(count as u64) && ran.text.contains(&human(size)),
                format!("(c) the {name} run states {count} {what} ({})", human(size)),
            );
        }
    }

    let live = built.live_rows(&removed);
    let needed = live
        .clone()
        .unwrap_or_else(|| (0..case.rows.len()).collect());
    must(
        needed
            .iter()
            .all(|row| rows.contains(&format!("hash-{row}"))),
        format!("(d) seed rows in use survive: {needed:?}, left {rows:?}"),
    );
    for (index, bucket) in case.buckets.iter().enumerate() {
        let dir = lab.cache().join("checkouts").join(bucket_id(index));
        let intact = |name: &str, size: usize| {
            fs::read(dir.join(name)).is_ok_and(|bytes| bytes == vec![0; size])
        };
        must(
            bucket.preserved == 0
                || intact("context-atlas/keep.md", bucket.preserved) && intact("notes.txt", 10),
            format!("(e) preserved files stay in bucket {index}"),
        );
    }

    must(
        forced.ok || explains(&forced),
        "(f) the forced run explains its exit code".into(),
    );
    let has_plan = !removed.is_empty() || !retired.is_empty() || rows.len() < case.rows.len();
    must(
        dry.ok || has_plan || explains(&dry),
        "(f) the dry run explains its exit code".into(),
    );
    let met = budget.is_none_or(|budget| bytes <= budget);
    must(met || !forced.ok, "a missed budget is not a success".into());

    // The model of the seed store must fit what cleaning left behind.
    if rows.len() == needed.len() && !case.seeds_busy {
        let expected = built.bytes_after(&removed);
        must(
            retired != expected_retired || bytes.abs_diff(expected) <= 8 * 1024,
            format!("the model is wrong: expected {expected} bytes, found {bytes}"),
        );
    }

    coverage.note("all", true);
    coverage.note("within the budget at once", budget.is_some() && base_fits);
    coverage.note("budget met by eviction", reachable && !base_fits);
    coverage.note("budget out of reach", !reachable);
    coverage.note("both limits", budget.is_some() && case.older_than.is_some());
    coverage.note("age limit only", budget.is_none());
    coverage.note(
        "unreadable store removed",
        removed.iter().any(|&index| {
            let store = case.buckets[index].current.as_ref().unwrap();
            store.unreadable.is_some()
        }),
    );
    let store = |index: &usize| case.buckets[*index].current.as_ref().unwrap();
    // A later one in the order stays although this one goes.
    let passed_over = |unreadable: bool| {
        let went = others.iter().position(|index| removed.contains(index));
        others[went.unwrap_or(others.len())..].iter().any(|index| {
            !removed.contains(index) && store(index).unreadable.is_some() == unreadable
        })
    };
    coverage.note(
        "older store kept after a newer one went",
        passed_over(false),
    );
    coverage.note(
        "unreadable store kept after another one went",
        passed_over(true),
    );
    coverage.note("seed rows removed", rows.len() < case.rows.len());

    if wrong.is_empty() {
        return Ok(());
    }
    Err(format!(
        "{}\nlimits: {args:?}\nbudget reachable now: {reachable}\n\
         past the age limit: {past_age:?}, the others in the order of keeping: {others:?}\n\
         current stores removed: {removed:?}, expected {planned:?}\n\
         bytes: {} in total, {} in seeds, current {:?}, retired {:?}, {bytes} left\n\
         --- dry\n{}\n--- forced\n{}",
        wrong.join("\n"),
        built.total,
        built.seeds,
        built.current,
        built.retired,
        dry.text,
        forced.text
    ))
}

/// The output gives a cause, not only a summary.
fn explains(ran: &Ran) -> bool {
    let text = ran.text.to_lowercase();
    text.lines().any(|line| {
        ["skipped", "cannot", "keeping", "budget", "--max-size"]
            .iter()
            .any(|word| line.contains(word))
    })
}

/// Take simpler cases as long as they fail, too.
fn reduce(mut case: Case, mut failure: String) -> (Case, String) {
    let end = Instant::now() + DEADLINE;
    'again: while Instant::now() < end {
        for simpler in case.simpler() {
            if let Err(found) = check_case(&simpler, &mut Coverage::default()) {
                (case, failure) = (simpler, found);
                continue 'again;
            }
        }
        break;
    }
    (case, failure)
}

fn random_caches_follow_the_rule(first_seed: u64, cases: u64, uneven_rows: bool) {
    let setting = |name: &str| -> Option<u64> { std::env::var(name).ok()?.parse().ok() };
    let first_seed = setting("LOCT_TEST_SEED").unwrap_or(first_seed);
    let given = setting("LOCT_TEST_CASES");
    let cases = given.unwrap_or(cases);
    let next = AtomicU64::new(0);
    let coverage = Mutex::new(Coverage::default());
    let failures = Mutex::new(BTreeMap::new());
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                let mut seen = Coverage::default();
                loop {
                    let at = next.fetch_add(1, Ordering::Relaxed);
                    if at >= cases || failures.lock().unwrap().len() >= 5 {
                        break;
                    }
                    let seed = first_seed + at;
                    let case = Case::random(seed, uneven_rows);
                    if let Err(failure) = check_case(&case, &mut seen) {
                        failures.lock().unwrap().insert(seed, (case, failure));
                    }
                }
                let mut coverage = coverage.lock().unwrap();
                for (what, count) in seen.0 {
                    *coverage.0.entry(what).or_default() += count;
                }
            });
        }
    });
    let failures = failures.into_inner().unwrap();
    let coverage = coverage.into_inner().unwrap().0;
    println!("cases from seed {first_seed}: {coverage:?}");
    if let Some((seed, (case, failure))) = failures.iter().next() {
        let (small, small_failure) = reduce(case.clone(), failure.clone());
        panic!(
            "failing seeds: {:?}\n\nseed {seed}: {case:#?}\n{failure}\n\n\
             === reduced ===\n{small:#?}\n{small_failure}",
            failures.keys().collect::<Vec<_>>()
        );
    }
    if given.is_none() {
        for (what, count) in coverage {
            // Rare with random stores. Direct tests cover these two as well.
            let least = if what.contains("kept after") { 1 } else { 5 };
            assert!(count >= least, "only {count} cases with: {what}");
        }
    }
}

#[test]
fn random_caches_with_seed_rows_of_one_size_follow_the_rule() {
    random_caches_follow_the_rule(1, 120, false);
}

/// Seed rows differ a lot in size, as the analysed files do.
#[test]
fn random_caches_with_seed_rows_of_any_size_follow_the_rule() {
    random_caches_follow_the_rule(1_000_001, 120, true);
}

// --- preserved behaviour ---------------------------------------------------

fn never_follows_a_linked_bucket(mode: &[&str]) {
    let lab = Lab::new();
    let repo = lab.repo("alpha");
    let outside = lab.dir.path().join("outside");
    for name in [SNAPSHOT_DB_FILE, RETIRED_DB] {
        age(&put(outside.join(name), 50_000), 40);
    }
    symlink(&outside, lab.cache().join("checkouts/linked")).unwrap();
    age(&repo.db(), 30);

    let ran = lab.clean(mode);

    for name in [SNAPSHOT_DB_FILE, RETIRED_DB] {
        assert!(
            outside.join(name).is_file(),
            "{mode:?} removed {name} outside the cache: {}",
            ran.text
        );
    }
}

#[test]
fn max_size_never_follows_a_linked_bucket_out_of_the_cache() {
    never_follows_a_linked_bucket(&["--max-size", "1KB", "--force"]);
}

#[test]
fn older_than_never_follows_a_linked_bucket_out_of_the_cache() {
    never_follows_a_linked_bucket(&["--older-than", "5d", "--force"]);
}

#[test]
fn all_never_follows_a_linked_bucket_out_of_the_cache() {
    never_follows_a_linked_bucket(&["--all", "--force"]);
}

#[test]
fn a_checkout_that_cannot_be_measured_is_kept() {
    let lab = Lab::new();
    let repo = lab.repo("alpha");
    lab.keep_only_checkouts();
    age(&repo.db(), 30);
    let sealed = repo.bucket.join("context-atlas/sealed");
    fs::create_dir_all(&sealed).unwrap();
    fs::set_permissions(&sealed, fs::Permissions::from_mode(0o000)).unwrap();
    let readable = fs::read_dir(&sealed).is_ok();

    let ran = lab.clean(&["--max-size", "1KB", "--force"]);

    fs::set_permissions(&sealed, fs::Permissions::from_mode(0o755)).unwrap();
    if readable {
        // Permissions do not bind the superuser; there is nothing to test.
        return;
    }
    assert!(repo.db().is_file(), "{}", ran.text);
    assert!(
        ran.names(
            &repo.id,
            &["measure", "unreadable", "permission", "incomplete"]
        ),
        "the output names the checkout and the cause: {}",
        ran.text
    );
}
