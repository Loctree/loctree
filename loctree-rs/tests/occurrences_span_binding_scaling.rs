//! Occurrence enrichment cost contract: binding proven span ends.
//!
//! `loct occurrences <SYMBOL>` names the enclosing symbol of every hit. To do
//! that, enrichment binds a proven span end for every symbol in every file
//! that has hits. That binding must cost roughly linear time in the size of
//! the file, hits included. It must not re-split or re-scan the whole file
//! once per symbol, and it must not redo the whole file's binding once per hit.
//!
//! Contract A (scaling): a synthetic Rust file with N brace-bodied functions
//! and one hit in every `HIT_EVERY`-th function is enriched at N and at 4N.
//! Symbols, lines and hits all grow 4x. Linear binding costs about 4x; a
//! whole-file pass per symbol (symbols x lines) or per hit (hits x lines)
//! costs about 16x; both together cost about 64x. The test asserts on the
//! ratio of median enrichment times, never on absolute seconds.
//!
//! Only `enrich_with_snapshot` is timed, in process, against the snapshot the
//! CLI wrote. Process start-up and snapshot load are a fixed 30-50 ms in a
//! debug build, and they would dilute a 16x term below the threshold.
//!
//! Contract B (behaviour): on a small file of the same shape, a hit inside
//! `fn f_k` is enclosed by `f_k`, a hit on the closing brace line still
//! belongs to `f_k`, and a hit on a line between two functions or after the
//! last one is not attributed to a neighbouring function.
//!
//! 𝚅𝚒𝚋𝚎𝚌𝚛𝚊𝚏𝚝𝚎𝚍. with AI Agents by Vetcoders (c)2024-2026 LibraxisAI

use std::time::{Duration, Instant};

use assert_cmd::cargo::cargo_bin_cmd;
use loctree::analyzer::occurrences::{enrich_with_snapshot, scan_files};
use loctree::snapshot::Snapshot;
use serde_json::Value;
use tempfile::TempDir;

const HIT: &str = "target_symbol";
const FILE: &str = "src/lib.rs";
/// Every generated function spans exactly this many lines.
const LINES_PER_FN: usize = 5;
/// The hit sits on the third line of its function.
const HIT_LINE_IN_FN: usize = 3;

/// Fixture root plus a private cache dir, both outside the repository.
struct Project {
    root: TempDir,
    cache: TempDir,
}

impl Project {
    fn new(files: &[(&str, &str)]) -> Self {
        let root = tempfile::tempdir().unwrap();
        for (path, content) in files {
            let target = root.path().join(path);
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(target, content).unwrap();
        }
        Self {
            root,
            cache: tempfile::tempdir().unwrap(),
        }
    }

    fn run(&self, args: &[&str]) -> Value {
        let output = cargo_bin_cmd!("loct")
            .current_dir(self.root.path())
            .env("LOCT_CACHE_DIR", self.cache.path())
            .env("LOCT_OPEN_BROWSER", "0")
            .env(loctree::snapshot::LOCT_ALLOW_NON_GIT_ROOT_ENV, "1")
            .args(args)
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        serde_json::from_slice(&output).expect("CLI JSON response")
    }

    /// Build the snapshot with a query that has no hits, so the cold run
    /// never pays for enrichment, then load what the CLI wrote.
    fn snapshot(&self) -> Snapshot {
        let cold = self.run(&["occurrences", "zz_identifier_with_no_hits", "--json"]);
        assert_eq!(cold["total"], 0, "warm-up query must not hit: {cold}");
        // Canonical consumer read: `loct snapshot export` (DB-first — no
        // snapshot.json is published by default).
        let out_dir = tempfile::tempdir().expect("export dir");
        let out = out_dir.path().join("export.json");
        cargo_bin_cmd!("loct")
            .current_dir(self.root.path())
            .env("LOCT_CACHE_DIR", self.cache.path())
            .env("LOCT_OPEN_BROWSER", "0")
            .env(loctree::snapshot::LOCT_ALLOW_NON_GIT_ROOT_ENV, "1")
            .arg("snapshot")
            .arg("export")
            .arg(&out)
            .assert()
            .success();
        let envelope: Value = serde_json::from_slice(&std::fs::read(&out).expect("read export"))
            .expect("export JSON");
        serde_json::from_value(envelope["snapshot"].clone()).expect("snapshot payload")
    }
}

/// `functions` brace-bodied functions, `LINES_PER_FN` lines each. Function
/// `f_k` starts on line `LINES_PER_FN * k + 1`; every `hit_every`-th one calls
/// `target_symbol()` on its third line, the rest call something else.
fn rust_source(functions: usize, hit_every: usize) -> String {
    let mut source = String::with_capacity(functions * 64);
    for k in 0..functions {
        let call = if k % hit_every == 0 {
            "target_symbol();"
        } else {
            "other_call();"
        };
        source.push_str(&format!(
            "fn f_{k}() {{\n    let a = 1;\n    {call}\n    let b = 2;\n}}\n"
        ));
    }
    source
}

fn occurrences(json: &Value) -> &Vec<Value> {
    json["occurrences"]
        .as_array()
        .expect("response carries an `occurrences` array")
}

fn enclosing_name(hit: &Value) -> &str {
    hit["enclosing_symbol"]["name"].as_str().unwrap_or("<none>")
}

// ---------------------------------------------------------------------------
// Contract A: span binding scales linearly with the file
// ---------------------------------------------------------------------------

/// Function count at the small size. The large size is `SCALE` times this.
/// The unfixed code is cubic on this fixture: 4N takes seconds in debug,
/// while N stays well above timer noise.
const BASE_FUNCTIONS: usize = 100;
const SCALE: usize = 4;
/// One hit per `HIT_EVERY` functions, so the hit count grows with the file.
const HIT_EVERY: usize = 10;
/// Linear growth is ~4x and quadratic growth is ~16x. 8 is their geometric
/// mean: it absorbs a 2x timing error in either direction.
const MAX_RATIO: f64 = 8.0;
/// Take at least `MIN_SAMPLES` samples, then keep sampling while the size has
/// used less than `SAMPLE_BUDGET`, up to `MAX_SAMPLES`. Fast code gets many
/// samples. Slow code stops at the minimum.
const MIN_SAMPLES: usize = 3;
const MAX_SAMPLES: usize = 15;
const SAMPLE_BUDGET: Duration = Duration::from_millis(300);

struct Measurement {
    functions: usize,
    lines: usize,
    hits: usize,
    samples: Vec<Duration>,
    median: Duration,
}

/// Median wall time of `enrich_with_snapshot` on a fixture of `functions`
/// functions. Checks every enriched hit for correct attribution too, so a
/// binding that is fast because it is wrong cannot pass.
fn measure_enrichment(functions: usize) -> Measurement {
    let source = rust_source(functions, HIT_EVERY);
    let project = Project::new(&[(FILE, &source)]);
    let snapshot = project.snapshot();

    let literal = scan_files([(FILE, source.as_str())], HIT);
    let hits = functions.div_ceil(HIT_EVERY);
    assert_eq!(
        literal.occurrences.len(),
        hits,
        "fixture of {functions} functions has one `{HIT}` hit per {HIT_EVERY} functions"
    );

    let mut samples = Vec::new();
    let mut spent = Duration::ZERO;
    let mut enriched = None;
    while samples.len() < MIN_SAMPLES || (spent < SAMPLE_BUDGET && samples.len() < MAX_SAMPLES) {
        let mut results = literal.clone();
        let started = Instant::now();
        enrich_with_snapshot(&mut results, &snapshot);
        let elapsed = started.elapsed();
        spent += elapsed;
        samples.push(elapsed);
        enriched = Some(results);
    }

    let json = serde_json::to_value(enriched.expect("at least one sample"))
        .expect("serialize enriched occurrences");
    let occ = occurrences(&json);
    assert_eq!(occ.len(), hits, "enrichment keeps every hit");
    for hit in occ {
        let line = hit["line"].as_u64().expect("hit line") as usize;
        assert_eq!(
            line % LINES_PER_FN,
            HIT_LINE_IN_FN,
            "every hit sits on the third line of a function: {hit}"
        );
        let expected = format!("f_{}", line / LINES_PER_FN);
        assert_eq!(
            enclosing_name(hit),
            expected,
            "hit on line {line} of a {functions}-function file is enclosed by `{expected}`; \
             got enclosing_symbol = {}",
            hit["enclosing_symbol"]
        );
    }

    let mut sorted = samples.clone();
    sorted.sort();
    Measurement {
        functions,
        lines: functions * LINES_PER_FN,
        hits,
        median: sorted[sorted.len() / 2],
        samples,
    }
}

fn report(label: &str, m: &Measurement) {
    let samples: Vec<String> = m
        .samples
        .iter()
        .map(|d| format!("{:.2}", d.as_secs_f64() * 1e3))
        .collect();
    eprintln!(
        "[span-binding] {label}: {} functions, {} lines, {} hits -> median {:.2} ms \
         over {} samples [{}] ms",
        m.functions,
        m.lines,
        m.hits,
        m.median.as_secs_f64() * 1e3,
        m.samples.len(),
        samples.join(", ")
    );
}

#[test]
fn span_binding_cost_grows_linearly_with_file_size() {
    let small = measure_enrichment(BASE_FUNCTIONS);
    report("t(N) ", &small);
    let large = measure_enrichment(BASE_FUNCTIONS * SCALE);
    report("t(4N)", &large);

    let ratio = large.median.as_secs_f64() / small.median.as_secs_f64().max(1e-9);
    eprintln!(
        "[span-binding] t(4N)/t(N) = {ratio:.2} (linear ~4, quadratic ~16, cubic ~64; \
         limit {MAX_RATIO})"
    );
    assert!(
        ratio <= MAX_RATIO,
        "occurrence enrichment grew {ratio:.1}x when the file grew {SCALE}x \
         ({} -> {} functions, {} -> {} hits; median {:.1} ms -> {:.1} ms). \
         Binding proven span ends must be one linear pass per file: split the file \
         into lines once and bind every symbol from those lines, and bind each file \
         once no matter how many hits it has. A whole-file pass per symbol or per \
         hit shows up here as ~16x; both together as ~64x.",
        small.functions,
        large.functions,
        small.hits,
        large.hits,
        small.median.as_secs_f64() * 1e3,
        large.median.as_secs_f64() * 1e3,
    );
}

// ---------------------------------------------------------------------------
// Contract B: proven extents attribute hits to the right function
// ---------------------------------------------------------------------------

/// The scaling fixture's shape, small, with hits placed on the boundaries.
const BOUNDARY_RS: &str = "fn f_0() {
    let a = 1;
    target_symbol();
    let b = 2;
}
// target_symbol between f_0 and f_1
fn f_1() {
    let a = 1;
    target_symbol();
    let b = 2;
} // target_symbol on the closing brace of f_1
const AFTER_F1: fn() = target_symbol;
fn f_2() {
    let a = 1;
    target_symbol();
    let b = 2;
}
// target_symbol after the last function
";

fn boundary_occurrences() -> Value {
    Project::new(&[(FILE, BOUNDARY_RS)]).run(&["occurrences", HIT, "--json"])
}

fn hit_at_line(occ: &[Value], line: u64) -> &Value {
    let matching: Vec<&Value> = occ
        .iter()
        .filter(|o| o["file"] == FILE && o["line"] == line)
        .collect();
    assert_eq!(
        matching.len(),
        1,
        "expected exactly one `{HIT}` hit on {FILE}:{line}, got {matching:#?}"
    );
    matching[0]
}

#[test]
fn hits_inside_a_function_are_enclosed_by_that_function() {
    let json = boundary_occurrences();
    let occ = occurrences(&json);
    assert_eq!(
        json["total"], 7,
        "seven `{HIT}` hits in the fixture: {occ:#?}"
    );

    for (line, function, start) in [(3, "f_0", 1), (9, "f_1", 7), (15, "f_2", 13)] {
        let hit = hit_at_line(occ, line);
        assert_eq!(
            enclosing_name(hit),
            function,
            "the call on line {line} sits inside `fn {function}`; got enclosing_symbol = {}",
            hit["enclosing_symbol"]
        );
        assert_eq!(hit["enclosing_symbol"]["kind"], "function", "{hit}");
        assert_eq!(hit["enclosing_symbol"]["line"], start, "{hit}");
    }
}

#[test]
fn closing_brace_line_belongs_to_its_function() {
    let json = boundary_occurrences();
    let hit = hit_at_line(occurrences(&json), 11);
    assert_eq!(
        enclosing_name(hit),
        "f_1",
        "the proven extent of `fn f_1` ends on its closing brace (line 11), inclusive; \
         got enclosing_symbol = {}",
        hit["enclosing_symbol"]
    );
}

#[test]
fn hits_between_or_after_functions_are_not_given_to_a_neighbour() {
    let json = boundary_occurrences();
    let occ = occurrences(&json);

    for (line, place) in [
        (6, "between `f_0` and `f_1`"),
        (18, "after the last function"),
    ] {
        let hit = hit_at_line(occ, line);
        assert_eq!(
            hit["enclosing_symbol"]["kind"], "file",
            "a comment {place} (line {line}) is outside every function body, so the \
             file encloses it; got enclosing_symbol = {}",
            hit["enclosing_symbol"]
        );
        assert_eq!(enclosing_name(hit), FILE, "{hit}");
    }

    let hit = hit_at_line(occ, 12);
    assert_eq!(
        enclosing_name(hit),
        "AFTER_F1",
        "a `const` between `f_1` and `f_2` owns only its own line: the hit in its \
         initializer belongs to the const, not to `f_1` or `f_2`; got enclosing_symbol = {}",
        hit["enclosing_symbol"]
    );
    assert_eq!(hit["enclosing_symbol"]["kind"], "const", "{hit}");
}
