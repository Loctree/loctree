use std::fs;
use std::path::Path;
use std::process::Command as StdCommand;

use assert_cmd::Command;
use assert_cmd::cargo::cargo_bin_cmd;
use loctree::analyzer::health_inputs::structural_defects;
use loctree::repo_view::{REPO_VIEW_MAX_DEAD_TO_REMOVE, build_repo_view};
use loctree::snapshot::Snapshot;
use serde_json::Value;
use tempfile::TempDir;

fn loct_in(root: &Path, cache: &Path) -> Command {
    let mut cmd = cargo_bin_cmd!("loct");
    cmd.current_dir(root)
        .env("LOCT_CACHE_DIR", cache)
        .env("LOCT_OPEN_BROWSER", "0");
    cmd
}

fn snapshot_from_cache(root: &Path, cache: &Path) -> Snapshot {
    let out_dir = TempDir::new().expect("export dir");
    let out = out_dir.path().join("export.json");
    loct_in(root, cache)
        .args(["snapshot", "export"])
        .arg(&out)
        .assert()
        .success();
    let envelope: Value =
        serde_json::from_slice(&fs::read(&out).expect("read export")).expect("export JSON");
    serde_json::from_value(envelope["snapshot"].clone()).expect("snapshot payload")
}

fn init_git_repo(root: &Path) {
    let run_git = |args: &[&str]| {
        let status = StdCommand::new("git")
            .current_dir(root)
            .args(args)
            .status()
            .expect("run git");
        assert!(status.success(), "git {args:?} failed");
    };
    run_git(&["init", "-q"]);
    run_git(&["config", "user.email", "test@loctree.dev"]);
    run_git(&["config", "user.name", "Loctree Test"]);
}

fn commit_all(root: &Path, message: &str) {
    let run_git = |args: &[&str]| {
        let status = StdCommand::new("git")
            .current_dir(root)
            .args(args)
            .status()
            .expect("run git");
        assert!(status.success(), "git {args:?} failed");
    };
    run_git(&["add", "-A"]);
    run_git(&["commit", "-q", "-m", message]);
}

fn build_parity_fixture() -> TempDir {
    let dir = TempDir::new().expect("tempdir");
    let root = dir.path();
    init_git_repo(root);

    // 1. Strict TS import cycle (strict_a <-> strict_b)
    fs::write(
        root.join("strict_a.ts"),
        "import { strictB } from './strict_b';\nexport const strictA = () => strictB();\n",
    )
    .unwrap();
    fs::write(
        root.join("strict_b.ts"),
        "import { strictA } from './strict_a';\nexport const strictB = () => strictA();\n",
    )
    .unwrap();

    // 2. Lazy Python import cycle (`lazy_a` imports `lazy_b` inside a function, `lazy_b` imports `lazy_a` at top level)
    fs::write(
        root.join("lazy_a.py"),
        "def load_lazy_b() -> int:\n    from lazy_b import lazy_b\n    return lazy_b()\n\ndef lazy_a() -> int:\n    return 1\n",
    )
    .unwrap();
    fs::write(
        root.join("lazy_b.py"),
        "from lazy_a import lazy_a\n\ndef lazy_b() -> int:\n    return lazy_a() + 1\n",
    )
    .unwrap();

    // 3. Python idiom twin (`main` with typed signature in two files) + real typed TS exact duplicate twin (`dupHelper` in two files)
    //    + mutual call edges inside Python files.
    fs::write(
        root.join("dup_one.ts"),
        "interface LocalCfg { count: number; }\nexport function dupHelper(input: LocalCfg): LocalCfg { return input; }\n",
    )
    .unwrap();
    fs::write(
        root.join("dup_two.ts"),
        "interface LocalCfg { count: number; }\nexport function dupHelper(input: LocalCfg): LocalCfg { return input; }\n",
    )
    .unwrap();
    fs::write(
        root.join("worker_one.py"),
        "def main(flag: bool) -> int:\n    return helper_a()\n\ndef helper_a() -> int:\n    return 1\n",
    )
    .unwrap();
    fs::write(
        root.join("worker_two.py"),
        "def main(flag: bool) -> int:\n    return helper_b()\n\ndef helper_b() -> int:\n    return 2\n",
    )
    .unwrap();

    // 4. >10 dead exports to prove bounded quick_wins.dead_to_remove
    let mut dead_src = String::new();
    for i in 0..14 {
        dead_src.push_str(&format!(
            "export function unusedExport{i:02}() {{ return {i}; }}\n"
        ));
    }
    fs::write(root.join("dead_pool.ts"), dead_src).unwrap();

    commit_all(root, "fixture");
    dir
}

#[test]
fn cli_repo_view_uses_db_first_cache_without_forcing_full_rescan() {
    let fixture = build_parity_fixture();
    let cache = TempDir::new().expect("cache");
    let root = fixture.path();

    // Without a snapshot, --no-scan must fail instead of forcing a full scan.
    loct_in(root, cache.path())
        .args(["--no-scan", "repo-view"])
        .assert()
        .failure();

    // Populate the DB-first snapshot via `loct scan`.
    loct_in(root, cache.path())
        .args(["scan"])
        .assert()
        .success();

    // Now `loct --no-scan --fail-stale repo-view` must succeed purely from the DB-first cache.
    let cached_out = loct_in(root, cache.path())
        .args(["--no-scan", "--fail-stale", "repo-view"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let cached_json: Value = serde_json::from_slice(&cached_out).expect("repo-view JSON");

    // Plain `loct repo-view` returns the exact same snapshot fingerprint and counts.
    let plain_out = loct_in(root, cache.path())
        .args(["repo-view"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let plain_json: Value = serde_json::from_slice(&plain_out).expect("plain repo-view JSON");
    assert_eq!(
        cached_json["snapshot"]["fingerprint"]["value"],
        plain_json["snapshot"]["fingerprint"]["value"]
    );
    assert_eq!(cached_json["health"], plain_json["health"]);
    assert_eq!(cached_json["summary"], plain_json["summary"]);

    // `--fresh` also works cleanly.
    loct_in(root, cache.path())
        .args(["--fresh", "repo-view"])
        .assert()
        .success();
}

#[test]
fn cli_repo_view_matches_canonical_builder_cycles_twins_dead_and_stays_bounded() {
    let fixture = build_parity_fixture();
    let cache = TempDir::new().expect("cache");
    let root = fixture.path().canonicalize().expect("canonical root");

    let repo_view_out = loct_in(&root, cache.path())
        .args(["repo-view"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    assert!(
        repo_view_out.len() < 8_192,
        "repo-view stdout must remain compact (<8 KB), got {} bytes",
        repo_view_out.len()
    );
    let repo_view_json: Value = serde_json::from_slice(&repo_view_out).expect("repo-view JSON");

    // Compare against `loct cycles --json` and `loct dead --json --full`.
    let cycles_out = loct_in(&root, cache.path())
        .args(["cycles", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let cycles_json: Value = serde_json::from_slice(&cycles_out).expect("cycles JSON");
    let cli_strict_cycles = cycles_json["classifiedCycles"]
        .as_array()
        .expect("classifiedCycles")
        .len() as u64;

    let dead_out = loct_in(&root, cache.path())
        .args(["dead", "--json", "--full"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let dead_json: Vec<Value> = serde_json::from_slice(&dead_out).expect("dead JSON array");
    let cli_dead_total = dead_json.len() as u64;

    assert_eq!(
        repo_view_json["health"]["cycles"].as_u64(),
        Some(cli_strict_cycles)
    );
    assert_eq!(repo_view_json["health"]["cycles"].as_u64(), Some(1));
    assert_eq!(repo_view_json["health"]["lazy_cycles"].as_u64(), Some(1));
    assert_eq!(
        repo_view_json["health"]["dead_exports"]["total"].as_u64(),
        Some(cli_dead_total)
    );

    // Quick-wins list is bounded at REPO_VIEW_MAX_DEAD_TO_REMOVE while totals reflect full count.
    let dead_to_remove = repo_view_json["quick_wins"]["dead_to_remove"]
        .as_array()
        .expect("dead_to_remove");
    assert_eq!(dead_to_remove.len(), REPO_VIEW_MAX_DEAD_TO_REMOVE);
    assert!(
        repo_view_json["quick_wins"]["dead_to_remove_total"]
            .as_u64()
            .unwrap()
            >= 14
    );
    assert_eq!(
        repo_view_json["quick_wins"]["dead_to_remove_truncated"].as_bool(),
        Some(true)
    );

    // Compare directly against the shared library builder (which MCP calls) on the same DB-first snapshot.
    let snapshot = snapshot_from_cache(&root, cache.path());
    let lib_view = build_repo_view(&snapshot, &root);
    let lib_json = serde_json::to_value(&lib_view).expect("lib view json");

    assert_eq!(repo_view_json["health"], lib_json["health"]);
    assert_eq!(repo_view_json["summary"], lib_json["summary"]);
    assert_eq!(repo_view_json["top_hubs"], lib_json["top_hubs"]);
    assert_eq!(repo_view_json["quick_wins"], lib_json["quick_wins"]);

    // Verify `structural_defects` agrees on cycles and twins (idiom twin `main` filtered out).
    let defects = structural_defects(&snapshot, &[], &[], 0);
    assert_eq!(
        lib_view.health.cycles,
        defects.breaking_cycles + defects.structural_cycles
    );
    // Only `dup_helper` (not `main` idiom twin) counts as a twin!
    assert_eq!(lib_view.health.twins, 1);
}
