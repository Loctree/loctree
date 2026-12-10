//! Cold `loct scan` of one Rust file must grow at most like n·log n.
//!
//! A synthetic repo whose only source file holds N brace-bodied functions
//! (`fn f_k() { … }`) is scanned cold at N and at 4N. Linear growth is 4×.
//! n·log n at the sizes this file uses is about
//! `4 · log(4N) / log(N) ≈ 5`. Quadratic growth is 16×. A half-fix that
//! leaves one nested pass (about N^1.5) is 8×. The ceiling is 6: above
//! n·log n, below both a half-fix and a full square. The assertion is on
//! the ratio of median wall times, never on absolute seconds, and only
//! once `t(N)` is at least 50 ms so the ratio is not timer noise.
//!
//! The unfixed scan reaches ~16× at 2000→8000 functions. One sample of
//! that larger step is about 36 s, so three samples do not fit in this
//! file. At 800→3200 the same scan measures about 13× and the file
//! finishes in about 12 s. 13× is still above 6 and above a half-fix.
//!
//! `loct scan` is `Mode::Init`, which calls [`loctree::snapshot::run_init`].
//! That call is timed in process. Process startup is a fixed few tens of
//! milliseconds in a debug build; at a size that keeps this file under
//! 30 s it would pull a 16× term down toward the ceiling. The same cut is
//! why `occurrences_span_binding_scaling` times `enrich_with_snapshot`
//! instead of the `loct` binary.
//!
//! Each sample is a new temp root with the project cache removed first, so
//! the scan is cold: no mtime incremental reuse. A trailing comment unique
//! to the sample keeps a content-addressed memo from turning later samples
//! into hits. The median uses at least three samples.
//!
//! The scan also has to be right. After every timed scan, and in the
//! behaviour test, `snapshot.json` must list every `f_k` as a function on
//! its declaration line.
//!
//! Mutants this file refuses:
//! - A fix that drops items, or records the wrong line, fails
//!   `snapshot_lists_every_function_on_its_declaration_line` and the same
//!   check inside the scaling samples. That includes a fast path that
//!   skips the file once N is large: the small behaviour fixture can still
//!   pass while `t(4N)` collapses, so the scaling samples check the full
//!   set too.
//! - A half-fix that removes only one quadratic pass (ratio stays near 8,
//!   or near 16) still fails the `<= 6` assertion.
//! - A fix that is linear, or n·log n, and still records every function on
//!   the right line, goes green.
//!
//! 𝚅𝚒𝚋𝚎𝚌𝚛𝚊𝚏𝚝𝚎𝚍. with AI Agents by Vetcoders (c)2024-2026 LibraxisAI

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use loctree::args::ParsedArgs;
use loctree::snapshot::{self, Snapshot};
use loctree::types::Mode;
use tempfile::TempDir;

const FILE: &str = "src/lib.rs";
/// Every generated function occupies exactly this many lines.
const LINES_PER_FN: usize = 4;

/// Function count at the small size. The large size is `SCALE` times this.
/// A debug cold scan of N is well above 50 ms. Four times N (3200), taken
/// three times, still leaves this file under 30 s. On the unfixed scanner
/// that pair measures about 13×. The published ~16× pair (2000→8000) does
/// not fit three samples in that budget.
const BASE_FUNCTIONS: usize = 800;
const SCALE: usize = 4;
/// See the module comment. 6 is above n·log n (~5) and below N^1.5 (~8)
/// and N^2 (~16).
const MAX_RATIO: f64 = 6.0;
const MIN_MEDIAN: Duration = Duration::from_millis(50);

const MIN_SAMPLES: usize = 3;
const MAX_SAMPLES: usize = 5;
/// Extra samples after the minimum, only while this budget remains.
/// A quadratic 4N stops at `MIN_SAMPLES` instead of burning the 30 s cap.
const SAMPLE_BUDGET: Duration = Duration::from_millis(250);

/// Behaviour fixture: small enough to be noise next to the scaling samples,
/// large enough that the first, a middle, and the last function are distinct.
const BEHAVIOR_FUNCTIONS: usize = 12;

/// Integration tests link the library with `cfg(test)` off, so snapshot
/// cache resolution reads the process environment. Hold this across the
/// set and the scan. Tests in this file take it; cargo runs this binary
/// apart from the other integration-test binaries.
static SCAN_ENV: Mutex<()> = Mutex::new(());

struct ScanEnv {
    _cache: TempDir,
    prev_cache: Option<OsString>,
    prev_allow: Option<OsString>,
}

impl ScanEnv {
    fn install() -> Self {
        let cache = tempfile::tempdir().expect("private cache dir");
        let prev_cache = std::env::var_os("LOCT_CACHE_DIR");
        let prev_allow = std::env::var_os(snapshot::LOCT_ALLOW_NON_GIT_ROOT_ENV);
        let env = Self {
            _cache: cache,
            prev_cache,
            prev_allow,
        };
        // SAFETY: `SCAN_ENV` is held by the caller for the whole `ScanEnv`
        // lifetime, and `run_init` does not detach a thread that reads these
        // keys after it returns. Drop restores the previous values, including
        // on panic. Integration tests cannot use the library's `cfg(test)`
        // overlay: that overlay is not in the artifact this binary links.
        unsafe {
            std::env::set_var("LOCT_CACHE_DIR", env._cache.path());
            std::env::set_var(snapshot::LOCT_ALLOW_NON_GIT_ROOT_ENV, "1");
        }
        env
    }
}

impl Drop for ScanEnv {
    fn drop(&mut self) {
        restore("LOCT_CACHE_DIR", self.prev_cache.as_deref());
        restore(
            snapshot::LOCT_ALLOW_NON_GIT_ROOT_ENV,
            self.prev_allow.as_deref(),
        );
    }
}

fn restore(key: &str, previous: Option<&OsStr>) {
    // SAFETY: caller holds `SCAN_ENV` until this returns. See `ScanEnv::install`.
    unsafe {
        match previous {
            Some(value) => std::env::set_var(key, value),
            None => std::env::remove_var(key),
        }
    }
}

/// Run `body` with a private cache env. The lock is acquired first and
/// released last, so the restore in `ScanEnv`'s destructor still happens
/// inside the critical section (locals drop in reverse declaration order).
fn with_scan_env<R>(body: impl FnOnce() -> R) -> R {
    let _lock = SCAN_ENV
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let _env = ScanEnv::install();
    body()
}

struct Project {
    root: TempDir,
}

impl Project {
    fn new(functions: usize, salt: usize) -> Self {
        let root = tempfile::tempdir().expect("fixture root");
        let path = root.path().join(FILE);
        std::fs::create_dir_all(path.parent().expect("src parent")).expect("create src");
        std::fs::write(path, rust_source(functions, salt)).expect("write fixture");
        Self { root }
    }

    fn root(&self) -> &Path {
        self.root.path()
    }
}

/// `functions` brace-bodied items, `LINES_PER_FN` lines each, then one
/// comment that differs per sample. `f_k` is declared on line
/// `LINES_PER_FN * k + 1`.
fn rust_source(functions: usize, salt: usize) -> String {
    let mut source = String::with_capacity(functions * 48 + 24);
    for k in 0..functions {
        source.push_str(&format!(
            "fn f_{k}() {{\n    let a = 1;\n    let b = 2;\n}}\n"
        ));
    }
    source.push_str(&format!("// sample {salt}\n"));
    source
}

/// Arguments `loct scan` builds for `Mode::Init`, minus the one-time
/// `.gitignore` append. That write is not a function of N. `quiet` stays
/// off because `run_init` (what the CLI calls) prints the summary.
fn scan_args(root: &Path) -> ParsedArgs {
    ParsedArgs {
        mode: Mode::Init,
        force_non_git: true,
        use_gitignore: true,
        allow_gitignore_mutation: false,
        root_list: vec![root.to_path_buf()],
        ..Default::default()
    }
}

fn forget_cache(root: &Path) {
    let cache = snapshot::project_cache_dir(root);
    if cache.exists() {
        std::fs::remove_dir_all(&cache).expect("wipe project cache before a cold scan");
    }
}

fn cold_scan(root: &Path, parsed: &ParsedArgs) -> Duration {
    forget_cache(root);
    let roots = [root.to_path_buf()];
    let started = Instant::now();
    snapshot::run_init(&roots, parsed).expect("cold loct scan");
    started.elapsed()
}

fn declaration_line(index: usize) -> usize {
    index * LINES_PER_FN + 1
}

/// Every `f_k` is a function local on the line the fixture declared it.
fn assert_snapshot_functions(root: &Path, functions: usize) {
    let snapshot = Snapshot::load(root).expect("read snapshot written by the cold scan");
    let file = snapshot
        .files
        .iter()
        .find(|file| file.path == FILE)
        .unwrap_or_else(|| {
            let paths: Vec<&str> = snapshot
                .files
                .iter()
                .map(|file| file.path.as_str())
                .collect();
            panic!("snapshot has no `{FILE}`; files = {paths:?}");
        });

    let mut found: BTreeMap<String, usize> = BTreeMap::new();
    for symbol in &file.local_symbols {
        if symbol.kind != "function" {
            continue;
        }
        let line = symbol
            .line
            .unwrap_or_else(|| panic!("function `{}` has no line", symbol.name));
        let previous = found.insert(symbol.name.clone(), line);
        assert!(
            previous.is_none(),
            "function `{}` recorded twice ({previous:?} and {line})",
            symbol.name
        );
    }

    assert_eq!(
        found.len(),
        functions,
        "snapshot lists {} functions, fixture declared {functions}",
        found.len()
    );
    for index in 0..functions {
        let name = format!("f_{index}");
        let expected = declaration_line(index);
        let line = found
            .get(&name)
            .unwrap_or_else(|| panic!("snapshot is missing `{name}`"));
        assert_eq!(
            *line, expected,
            "`{name}` is declared on line {expected}, snapshot says {line}"
        );
    }
}

struct Measurement {
    functions: usize,
    samples: Vec<Duration>,
    median: Duration,
}

fn measure(functions: usize) -> Measurement {
    let mut samples = Vec::new();
    let mut spent = Duration::ZERO;
    while samples.len() < MIN_SAMPLES || (spent < SAMPLE_BUDGET && samples.len() < MAX_SAMPLES) {
        let project = Project::new(functions, samples.len());
        let parsed = scan_args(project.root());
        let elapsed = cold_scan(project.root(), &parsed);
        assert_snapshot_functions(project.root(), functions);
        spent += elapsed;
        samples.push(elapsed);
    }
    Measurement {
        functions,
        median: median(&samples),
        samples,
    }
}

fn median(samples: &[Duration]) -> Duration {
    let mut sorted = samples.to_vec();
    sorted.sort();
    sorted[sorted.len() / 2]
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1e3
}

fn report(label: &str, measurement: &Measurement) {
    let samples: Vec<String> = measurement
        .samples
        .iter()
        .map(|sample| format!("{:.1}", ms(*sample)))
        .collect();
    eprintln!(
        "[scan-scaling] {label}: {} functions -> median {:.1} ms over {} samples [{}] ms",
        measurement.functions,
        ms(measurement.median),
        measurement.samples.len(),
        samples.join(", ")
    );
}

#[test]
fn cold_scan_of_one_rust_file_grows_at_most_n_log_n() {
    with_scan_env(|| {
        let small = measure(BASE_FUNCTIONS);
        report("t(N) ", &small);
        let large = measure(BASE_FUNCTIONS * SCALE);
        report("t(4N)", &large);

        assert!(
            small.median >= MIN_MEDIAN,
            "t(N) is {:.1} ms, below {} ms. The ratio is not meaningful yet; raise BASE_FUNCTIONS.",
            ms(small.median),
            MIN_MEDIAN.as_millis()
        );

        let ratio = large.median.as_secs_f64() / small.median.as_secs_f64().max(1e-9);
        eprintln!(
            "[scan-scaling] t(4N)/t(N) = {ratio:.2} (n log n ~5, linear ~4, N^1.5 ~8, quadratic ~16; limit {MAX_RATIO})"
        );
        assert!(
            ratio <= MAX_RATIO,
            "cold scan grew {ratio:.1}x when one file grew {SCALE}x ({} -> {} functions; median {:.1} ms -> {:.1} ms). \
         t(4N)/t(N) must stay <= {MAX_RATIO}: n log n is ~5 here, linear is 4, a remaining N^1.5 pass is ~8, quadratic is ~16.",
            small.functions,
            large.functions,
            ms(small.median),
            ms(large.median)
        );
    });
}

#[test]
fn snapshot_lists_every_function_on_its_declaration_line() {
    with_scan_env(|| {
        let project = Project::new(BEHAVIOR_FUNCTIONS, 0);
        let parsed = scan_args(project.root());
        let elapsed = cold_scan(project.root(), &parsed);
        eprintln!(
            "[scan-scaling] behaviour fixture: {BEHAVIOR_FUNCTIONS} functions scanned in {:.1} ms",
            ms(elapsed)
        );
        assert_snapshot_functions(project.root(), BEHAVIOR_FUNCTIONS);

        let snapshot = Snapshot::load(project.root()).expect("reload behaviour snapshot");
        let file = snapshot
            .files
            .iter()
            .find(|file| file.path == FILE)
            .expect("behaviour snapshot keeps src/lib.rs");
        assert!(
            file.exports
                .iter()
                .all(|export| !export.name.starts_with("f_")),
            "private fn f_k must not be recorded as an export: {:?}",
            file.exports
        );
        let f0 = file
            .local_symbols
            .iter()
            .find(|symbol| symbol.name == "f_0")
            .expect("f_0");
        let last_name = format!("f_{}", BEHAVIOR_FUNCTIONS - 1);
        let last = file
            .local_symbols
            .iter()
            .find(|symbol| symbol.name == last_name)
            .expect("last function");
        assert_eq!(f0.kind, "function");
        assert_eq!(f0.line, Some(declaration_line(0)));
        assert!(!f0.is_exported);
        assert_eq!(last.kind, "function");
        assert_eq!(last.line, Some(declaration_line(BEHAVIOR_FUNCTIONS - 1)));
    });
}
