//! Band 1 regression suite: SQLite diet, heavy build-dir ignores, subdirectory
//! read-only safety, `body --file` prefilter, D2-A findings (lint off by
//! default), `context` target budget and likely tests, and `doctor --json`
//! parity with its stale in-tree atlas warning.
//!
//! Written under COMPILE_EMBARGO: this file has never been compiled or run.
//! Every assertion states the contract it pins; a red test here is a finding to
//! investigate against the implementation, not a baseline to wave through.

use assert_cmd::cargo::cargo_bin_cmd;
use git2::{Repository, Signature};
use loctree::fs_utils::is_heavy_dir_name;
use loctree::snapshot_diet::{
    DietReason, VENDORED_RESOURCE_KIND, apply_diet, classify_by_content, classify_by_name,
    diet_analysis, is_dieted,
};
use loctree::types::{FileAnalysis, LocalSymbol, SymbolUsage};
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

/// A committed git repository holding `files` (relative path, contents), plus
/// an empty cache directory for `LOCT_CACHE_DIR`.
fn git_fixture(files: &[(&str, &str)]) -> (TempDir, TempDir) {
    let root = TempDir::new().expect("root");
    let cache = TempDir::new().expect("cache");
    let repo = Repository::init(root.path()).expect("git init");
    let mut index = repo.index().expect("index");
    for (rel, body) in files {
        let path = root.path().join(rel);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(&path, body).expect("write fixture file");
        index.add_path(Path::new(rel)).expect("stage fixture file");
    }
    index.write().expect("write index");
    let tree = repo
        .find_tree(index.write_tree().expect("tree id"))
        .expect("tree");
    let signature = Signature::now("Fixture", "fixture@example.invalid").expect("signature");
    repo.commit(Some("HEAD"), &signature, &signature, "fixture", &tree, &[])
        .expect("commit");
    (root, cache)
}

fn loct(cwd: &Path, cache: &Path) -> assert_cmd::Command {
    let mut cmd = cargo_bin_cmd!("loct");
    cmd.current_dir(cwd)
        .env("LOCT_CACHE_DIR", cache)
        .env("LOCT_NO_GITIGNORE", "1")
        .env("LOCT_OPEN_BROWSER", "0");
    cmd
}

fn scan(root: &Path, cache: &Path) {
    loct(root, cache).arg("scan").assert().success();
}

/// Every `snapshot.db` under `cache` with its `files` row count.
fn snapshot_db_counts(cache: &Path) -> BTreeMap<PathBuf, i64> {
    let mut found = BTreeMap::new();
    let mut directories = vec![cache.to_path_buf()];
    while let Some(directory) = directories.pop() {
        for entry in std::fs::read_dir(directory).expect("cache entries") {
            let path = entry.expect("cache entry").path();
            if path.is_dir() {
                directories.push(path);
            } else if path.file_name().is_some_and(|name| name == "snapshot.db") {
                let conn = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
                    .expect("open snapshot.db read-only");
                let count = conn
                    .query_row("SELECT COUNT(*) FROM files", [], |row| row.get::<_, i64>(0))
                    .expect("count files");
                found.insert(path, count);
            }
        }
    }
    found
}

/// Persisted `rel_path` values of the single checkout store under `cache`.
fn persisted_paths(cache: &Path) -> Vec<String> {
    let dbs: Vec<PathBuf> = snapshot_db_counts(cache).into_keys().collect();
    assert_eq!(dbs.len(), 1, "expected exactly one checkout store: {dbs:?}");
    let conn = Connection::open_with_flags(&dbs[0], OpenFlags::SQLITE_OPEN_READ_ONLY)
        .expect("open snapshot.db read-only");
    let mut stmt = conn
        .prepare("SELECT rel_path FROM files ORDER BY ord")
        .expect("prepare");
    stmt.query_map([], |row| row.get::<_, String>(0))
        .expect("query")
        .map(|row| row.expect("row"))
        .collect()
}

fn heavy_analysis(path: &str, language: &str, size: u64) -> FileAnalysis {
    FileAnalysis {
        path: path.to_string(),
        language: language.to_string(),
        size,
        local_symbols: vec![LocalSymbol {
            name: "t".to_string(),
            kind: "variable".to_string(),
            line: Some(1),
            context: String::new(),
            is_exported: false,
        }],
        symbol_usages: vec![SymbolUsage {
            name: "t".to_string(),
            line: 1,
            context: String::new(),
        }],
        ..Default::default()
    }
}

// ---------------------------------------------------------------------------
// Cut 1: SQLite diet
// ---------------------------------------------------------------------------

#[test]
fn minified_megablob_loses_symbol_tables_but_keeps_its_node() {
    let mut file = heavy_analysis("assets/cytoscape.min.js", "js", 181_900_000);
    let reason = diet_analysis(
        Path::new("."),
        Path::new("assets/cytoscape.min.js"),
        &mut file,
        false,
    );

    assert_eq!(reason, Some(DietReason::MinifiedName));
    assert!(file.local_symbols.is_empty(), "local_symbols must be shed");
    assert!(file.symbol_usages.is_empty(), "symbol_usages must be shed");
    assert_eq!(file.path, "assets/cytoscape.min.js", "node keeps its path");
    assert_eq!(file.size, 181_900_000, "node keeps its size");
    assert_eq!(
        file.resource_kind.as_deref(),
        Some(VENDORED_RESOURCE_KIND),
        "the marker is how tree/impact tell a dieted node from an empty file"
    );
    assert!(is_dieted(&file));
}

#[test]
fn generated_uniffi_swift_bindings_are_never_dieted() {
    let mut binding = heavy_analysis("Sources/Bridge/loctree_ffi.swift", "swift", 900_000);
    let reason = diet_analysis(
        Path::new("."),
        Path::new("Sources/Bridge/loctree_ffi.swift"),
        &mut binding,
        true,
    );

    assert_eq!(reason, None);
    assert_eq!(binding.local_symbols.len(), 1);
    assert_eq!(binding.symbol_usages.len(), 1);
    assert!(!is_dieted(&binding));
    assert_eq!(classify_by_name("Sources/Bridge/loctree_ffi.swift"), None);
}

#[test]
fn content_heuristics_flag_minified_blobs_only() {
    let one_giant_line = vec![b'a'; 64 * 1024];
    assert_eq!(
        classify_by_content(&one_giant_line),
        Some(DietReason::LongLine)
    );

    let mut tidy = Vec::new();
    while tidy.len() < 40 * 1024 {
        tidy.extend_from_slice(b"const answer = compute(value);\n");
    }
    assert_eq!(classify_by_content(&tidy), None, "ordinary source is kept");
    assert_eq!(
        classify_by_content(b"var a=1;"),
        None,
        "small files are kept"
    );

    let mut kept = heavy_analysis("src/app.js", "js", 1_000);
    assert_eq!(apply_diet(&mut kept), 2);
}

#[test]
fn build_artifact_directories_are_heavy_by_default() {
    for name in [
        ".build",
        ".swiftpm",
        "DerivedData",
        "target",
        "node_modules",
        ".next",
        "__pycache__",
        ".venv",
    ] {
        assert!(is_heavy_dir_name(name), "{name} must be skipped by default");
    }
    assert!(!is_heavy_dir_name("src"));
}

#[test]
fn scan_does_not_persist_swiftpm_or_derived_data_sources() {
    let (root, cache) = git_fixture(&[
        ("src/app.ts", "export const app = 1;\n"),
        (".build/checkouts/dep/dep.ts", "export const dep = 1;\n"),
        ("DerivedData/Build/gen.ts", "export const gen = 1;\n"),
    ]);
    scan(root.path(), cache.path());

    let paths = persisted_paths(cache.path());
    assert!(paths.iter().any(|p| p == "src/app.ts"), "{paths:?}");
    assert!(
        !paths
            .iter()
            .any(|p| p.starts_with(".build/") || p.starts_with("DerivedData/")),
        "build artifacts must stay out of the store: {paths:?}"
    );
}

// ---------------------------------------------------------------------------
// Cut 1: subdirectory read-only guard
// ---------------------------------------------------------------------------

#[test]
fn read_only_subdir_query_never_shrinks_the_root_snapshot() {
    let (root, cache) = git_fixture(&[
        ("src/a.ts", "export const a = 1;\n"),
        (
            "src/c.ts",
            "import { a } from './a';\nexport const c = a;\n",
        ),
        ("apps/app/b.ts", "export const b = 1;\n"),
    ]);
    scan(root.path(), cache.path());
    let before = snapshot_db_counts(cache.path());
    assert_eq!(before.len(), 1, "one checkout store: {before:?}");
    let root_files = *before.values().next().expect("root store");
    assert!(root_files >= 3, "root scan indexed the whole tree");

    // Exit status is irrelevant here (twins may report findings). What must
    // hold is that answering for a subdirectory leaves the store alone.
    let _ = loct(root.path(), cache.path())
        .args(["twins", "apps/app"])
        .output()
        .expect("twins on a subdirectory");

    let after = snapshot_db_counts(cache.path());
    assert_eq!(
        before, after,
        "a subdirectory read must neither shrink the root snapshot nor open a second bucket"
    );

    // Also verify `loct routes <subdir> --no-scan` keeps root snapshot.db intact.
    let routes_out = loct(root.path(), cache.path())
        .args(["routes", "apps/app", "--no-scan"])
        .output()
        .expect("routes on a subdirectory");
    assert!(
        routes_out.status.success(),
        "loct routes failed: {}",
        String::from_utf8_lossy(&routes_out.stderr)
    );
    assert_eq!(
        before,
        snapshot_db_counts(cache.path()),
        "loct routes on a subdirectory must never shrink the root snapshot"
    );
}

// ---------------------------------------------------------------------------
// Cut 2: body --file prefilter
// ---------------------------------------------------------------------------

#[test]
fn body_file_filter_selects_the_requested_definition() {
    let (root, cache) = git_fixture(&[
        ("a/x.ts", "export function shared() {\n  return 1;\n}\n"),
        ("b/y.ts", "export function shared() {\n  return 2;\n}\n"),
    ]);
    scan(root.path(), cache.path());

    let output = loct(root.path(), cache.path())
        .args(["body", "shared", "--file", "b/y.ts", "--json"])
        .output()
        .expect("body");
    assert!(
        output.status.success(),
        "body --file failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: Value = serde_json::from_slice(&output.stdout).expect("body JSON");
    let bodies = json["bodies"].as_array().expect("bodies array");
    assert_eq!(bodies.len(), 1, "exactly the filtered definition: {json}");
    assert!(
        bodies[0]["file"].as_str().unwrap_or("").ends_with("b/y.ts"),
        "{json}"
    );
    assert!(
        bodies[0]["source"]
            .as_str()
            .unwrap_or("")
            .contains("return 2"),
        "{json}"
    );
}

// ---------------------------------------------------------------------------
// Cut 2: D2-B findings (delegated linting, no custom JS/TS linters)
// ---------------------------------------------------------------------------

#[test]
fn findings_default_path_runs_no_disk_lint() {
    let (root, cache) = git_fixture(&[(
        "src/widget.tsx",
        "import { useEffect } from 'react';\nexport function Widget() {\n  useEffect(() => { setInterval(() => {}, 10); });\n  return null;\n}\n",
    )]);
    scan(root.path(), cache.path());
    let before = snapshot_db_counts(cache.path());

    let text_output = loct(root.path(), cache.path())
        .args(["findings"])
        .output()
        .expect("findings text");
    assert!(text_output.status.success());
    let text = String::from_utf8_lossy(&text_output.stdout);
    assert!(
        text.contains("oxlint"),
        "text note mentions oxlint:\n{text}"
    );
    assert!(
        text.contains("clippy"),
        "text note mentions clippy:\n{text}"
    );

    let output = loct(root.path(), cache.path())
        .args(["findings", "--json"])
        .output()
        .expect("findings");
    assert!(
        output.status.success(),
        "findings failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: Value = serde_json::from_slice(&output.stdout).expect("findings JSON");
    for lint in ["react_lint", "ts_lint", "memory_lint"] {
        assert!(
            json.get(lint).is_none(),
            "D2-B: `{lint}` must be removed from findings JSON: {json}"
        );
    }
    assert_eq!(json["delegated_linting"]["js_ts"], "oxlint");
    assert_eq!(json["delegated_linting"]["rust"], "clippy");
    assert!(
        json["delegated_linting"]["note"]
            .as_str()
            .is_some_and(|n| n.contains("oxlint") && n.contains("clippy")),
        "{json}"
    );

    let summary = loct(root.path(), cache.path())
        .args(["findings", "--summary"])
        .output()
        .expect("findings --summary");
    assert!(summary.status.success());
    let summary: Value = serde_json::from_slice(&summary.stdout).expect("summary JSON");
    for lint in ["react_lint", "ts_lint", "memory_lint"] {
        assert!(
            summary.get(lint).is_none(),
            "D2-B: summary carries no `{lint}` field: {summary}"
        );
    }

    assert_eq!(
        before,
        snapshot_db_counts(cache.path()),
        "findings is DB-first: it must not rewrite the store it just read"
    );
}

// ---------------------------------------------------------------------------
// Cut 2: context target budget and likely tests
// ---------------------------------------------------------------------------

#[test]
fn context_caps_changed_targets_and_says_how_many_were_omitted() {
    let names = ["one", "two", "three", "four", "five"];
    let files: Vec<(String, String)> = names
        .iter()
        .map(|name| {
            (
                format!("src/{name}.ts"),
                format!("export const {name} = 1;\n"),
            )
        })
        .collect();
    let refs: Vec<(&str, &str)> = files
        .iter()
        .map(|(path, body)| (path.as_str(), body.as_str()))
        .collect();
    let (root, cache) = git_fixture(&refs);
    scan(root.path(), cache.path());
    for (path, body) in &files {
        std::fs::write(root.path().join(path), format!("{body}// touched\n")).expect("touch");
    }

    let output = loct(root.path(), cache.path())
        .env("LOCT_CONTEXT_MAX_TARGETS", "2")
        .args(["context", "--changed", "--json"])
        .output()
        .expect("context --changed");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("target budget: composed 2"),
        "budget notice with the kept count must be printed: {stderr}"
    );
    assert!(
        stderr.contains("3 omitted"),
        "omitted count must be explicit: {stderr}"
    );
}

#[test]
fn context_likely_tests_find_rust_and_python_suites_by_convention() {
    let (root, cache) = git_fixture(&[
        ("src/engine.rs", "pub fn run() -> u32 { 1 }\n"),
        (
            "tests/engine.rs",
            "use fixture::engine::run;\n#[test]\nfn runs() { assert_eq!(run(), 1); }\n",
        ),
        ("pkg/engine_core.py", "def run():\n    return 1\n"),
        (
            "tests/test_engine_core.py",
            "from pkg.engine_core import run\n\n\ndef test_run():\n    assert run() == 1\n",
        ),
    ]);
    scan(root.path(), cache.path());

    for (scope_file, expected_test) in [
        ("src/engine.rs", "tests/engine.rs"),
        ("pkg/engine_core.py", "tests/test_engine_core.py"),
    ] {
        let output = loct(root.path(), cache.path())
            .args(["context", "--file", scope_file, "--json"])
            .output()
            .expect("context --file");
        assert!(
            output.status.success(),
            "context failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let json: Value = serde_json::from_slice(&output.stdout).expect("context JSON");
        let tests: Vec<&str> = json["action"]["likely_tests"]
            .as_array()
            .expect("likely_tests array")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(
            tests.contains(&expected_test),
            "{scope_file} must surface {expected_test}, got {tests:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// Cut 3: doctor --json parity and stale in-tree atlas warning
// ---------------------------------------------------------------------------

#[test]
fn doctor_json_defaults_to_the_same_checks_as_text() {
    let (root, cache) = git_fixture(&[("src/a.ts", "export const a = 1;\n")]);
    scan(root.path(), cache.path());

    let text = loct(root.path(), cache.path())
        .arg("doctor")
        .output()
        .expect("doctor text");
    assert!(
        text.status.success(),
        "{}",
        String::from_utf8_lossy(&text.stderr)
    );
    let text = String::from_utf8_lossy(&text.stdout).into_owned();

    let json = loct(root.path(), cache.path())
        .args(["doctor", "--json"])
        .output()
        .expect("doctor --json");
    assert!(
        json.status.success(),
        "{}",
        String::from_utf8_lossy(&json.stderr)
    );
    let json: Value = serde_json::from_slice(&json.stdout).expect("doctor JSON");
    let entries = json["entries"].as_array().expect("entries array");
    assert!(
        !entries.is_empty(),
        "bare `doctor --json` must report the project the text form reports: {json}"
    );
    let project_id = entries[0]["project_id"].as_str().expect("project_id");
    assert!(
        text.contains(project_id),
        "text and json must describe the same project ({project_id}): {text}"
    );
}

#[test]
fn doctor_and_context_name_a_stale_in_tree_atlas_beside_the_active_one() {
    let (root, cache) = git_fixture(&[("src/a.ts", "export const a = 1;\n")]);
    std::fs::create_dir_all(root.path().join(".loctree/context-atlas")).expect("legacy atlas");
    std::fs::write(root.path().join(".loctree/context-atlas/old.md"), "old\n").expect("old card");
    scan(root.path(), cache.path());

    let context = loct(root.path(), cache.path())
        .args(["context", "--json"])
        .output()
        .expect("context");
    let stderr = String::from_utf8_lossy(&context.stderr);
    let notice = stderr
        .lines()
        .find(|line| line.starts_with("stale in-tree context atlas at "))
        .unwrap_or_else(|| panic!("context must warn about the in-tree atlas: {stderr}"));
    assert!(notice.contains("active atlas_dir: "), "{notice}");

    let doctor = loct(root.path(), cache.path())
        .args(["doctor", "--json"])
        .output()
        .expect("doctor --json");
    let json: Value = serde_json::from_slice(&doctor.stdout).expect("doctor JSON");
    let warnings = json["warnings"].as_array().expect("warnings array");
    assert!(
        warnings.iter().filter_map(Value::as_str).any(|warning| {
            warning.starts_with("stale in-tree context atlas at ")
                && warning.contains("active atlas_dir: ")
        }),
        "doctor --json must carry the same warning: {json}"
    );
}

#[test]
fn doctor_project_json_reports_entries_and_corrupt_store_exits_nonzero() {
    let (root, cache) = git_fixture(&[("src/a.ts", "export const a = 1;\n")]);
    scan(root.path(), cache.path());

    // `loct doctor --project "$PWD" --json` must return non-empty entries.
    let project_str = root.path().display().to_string();
    let doctor_proj = loct(root.path(), cache.path())
        .args(["doctor", "--project", &project_str, "--json"])
        .output()
        .expect("doctor --project --json");
    assert!(
        doctor_proj.status.success(),
        "doctor --project --json failed: {}",
        String::from_utf8_lossy(&doctor_proj.stderr)
    );
    let proj_json: Value =
        serde_json::from_slice(&doctor_proj.stdout).expect("doctor --project JSON");
    let proj_entries = proj_json["entries"].as_array().expect("entries array");
    assert_eq!(
        proj_entries.len(),
        1,
        "doctor --project --json must return non-empty entries: {proj_json}"
    );

    // Corrupting snapshot.db must make BOTH `loct doctor --json` and `loct doctor`
    // exit non-zero while keeping JSON stdout valid and parseable.
    let db_paths: Vec<PathBuf> = snapshot_db_counts(cache.path()).into_keys().collect();
    assert_eq!(db_paths.len(), 1);
    std::fs::write(&db_paths[0], b"corrupt-sqlite-bytes").expect("corrupt snapshot.db");

    let corrupt_json = loct(root.path(), cache.path())
        .args(["doctor", "--json"])
        .output()
        .expect("corrupt doctor --json");
    assert!(
        !corrupt_json.status.success(),
        "corrupt store must make `loct doctor --json` exit non-zero"
    );
    let corrupt_val: Value =
        serde_json::from_slice(&corrupt_json.stdout).expect("corrupt doctor JSON must parse");
    assert!(
        corrupt_val["entries"][0]["scope_state"]["Corrupt"].is_string(),
        "expected Corrupt scope_state: {corrupt_val}"
    );

    let corrupt_text = loct(root.path(), cache.path())
        .arg("doctor")
        .output()
        .expect("corrupt doctor text");
    assert!(
        !corrupt_text.status.success(),
        "corrupt store must make `loct doctor` exit non-zero"
    );
}
