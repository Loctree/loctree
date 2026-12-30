//! Derived facts must cross analyzer upgrades through the shared acquisition authority.
//!
//! These fixtures model LEGACY JSON producers (0.15 caches rewritten in
//! place), so every run opts into the deprecated JSON publication via
//! `LOCT_SNAPSHOT_JSON=1`. DB-first generation fencing is covered by the
//! library `store_tests` and the e2e incompatible-cache regression.

use assert_cmd::cargo::cargo_bin_cmd;
use git2::{Repository, Signature};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Output;
use tempfile::TempDir;

fn fixture() -> (TempDir, TempDir) {
    let root = TempDir::new().expect("project");
    let cache = TempDir::new().expect("cache");
    for (name, source) in [
        (
            "a.ts",
            "import type { B } from './b.ts'; export interface A { b: B }",
        ),
        (
            "b.ts",
            "import type { A } from './a.ts'; export interface B { a: A }",
        ),
    ] {
        std::fs::write(root.path().join(name), source).expect("source");
    }
    let repo = Repository::init(root.path()).expect("git init");
    let mut index = repo.index().expect("index");
    for name in ["a.ts", "b.ts"] {
        index.add_path(Path::new(name)).expect("add");
    }
    let tree = repo
        .find_tree(index.write_tree().expect("tree id"))
        .expect("tree");
    let sig = Signature::now("Fixture", "fixture@example.invalid").expect("signature");
    repo.commit(Some("HEAD"), &sig, &sig, "fixture", &tree, &[])
        .expect("commit");
    (root, cache)
}

fn run(root: &Path, cache: &Path, args: &[&str]) -> Output {
    cargo_bin_cmd!("loct")
        .current_dir(root)
        .env("LOCT_CACHE_DIR", cache)
        .env("LOCT_NO_GITIGNORE", "1")
        .env("LOCT_OPEN_BROWSER", "0")
        .env("LOCT_SNAPSHOT_JSON", "1")
        .args(args)
        .output()
        .expect("CLI")
}

fn json(output: Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("CLI JSON")
}

// Include every cache file, not only snapshot JSON: refusal must not refresh fences,
// migrate legacy data, create lock files, or touch report artifacts.
fn contents(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut pending = vec![root.to_path_buf()];
    let mut files = BTreeMap::new();
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(dir).expect("entries") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                pending.push(path);
            } else {
                files.insert(path.clone(), std::fs::read(path).expect("bytes"));
            }
        }
    }
    files
}

fn rewrite_snapshots(cache: &Path, mut edit: impl FnMut(&mut Value)) {
    let mut count = 0;
    for path in contents(cache)
        .keys()
        .filter(|p| p.file_name().is_some_and(|n| n == "snapshot.json"))
    {
        let mut value: Value =
            serde_json::from_slice(&std::fs::read(path).expect("snapshot")).expect("JSON");
        edit(&mut value);
        std::fs::write(path, value.to_string()).expect("replace cache");
        count += 1;
    }
    assert!(count > 0);
    // These fixtures model a producer predating the immutable object store.
    // Keep complete legacy payloads and remove the newer producer's bindings:
    // byte edits without updating a binding are integrity failures, not schema
    // compatibility tests (the store has separate corruption regressions).
    for path in contents(cache)
        .keys()
        .filter(|p| p.file_name().is_some_and(|n| n == "snapshot.view.json"))
    {
        std::fs::remove_file(path).expect("legacy view fixture");
    }
    for name in ["objects", "inputs"] {
        let path = cache.join(name);
        if path.exists() {
            std::fs::remove_dir_all(path).expect("legacy producer fixture");
        }
    }
    for path in contents(cache)
        .keys()
        .filter(|p| p.file_name().is_some_and(|n| n == "snapshot.json"))
    {
        std::fs::write(path.with_file_name("snapshot.used"), b"").expect("warm legacy marker");
    }
}

#[test]
fn unknown_generation_rebuilds_raw_facts_before_relabeling_edges() {
    let (root, cache) = fixture();
    let edges = json(run(root.path(), cache.path(), &["[.edges[]]"]));
    assert_eq!(edges.as_array().expect("edges").len(), 2);
    rewrite_snapshots(cache.path(), |s| {
        s["metadata"]
            .as_object_mut()
            .expect("metadata")
            .remove("analysis_generation");
        for file in s["files"].as_array_mut().expect("files") {
            for import in file["imports"].as_array_mut().expect("imports") {
                import["type_only"] = false.into();
            }
            file["exports"] = serde_json::json!([]);
        }
        for edge in s["edges"].as_array_mut().expect("edges") {
            edge["label"] = "import".into();
        }
    });
    let cycles = json(run(root.path(), cache.path(), &["cycles", "--json"]));
    assert_eq!(
        cycles["classifiedCycles"].as_array().expect("cycles").len(),
        0
    );
    let rebuilt = json(run(root.path(), cache.path(), &["[.edges[]]"]));
    assert_eq!(rebuilt, edges);
    let symbols = json(run(
        root.path(),
        cache.path(),
        &["[.files[].exports[].name]"],
    ));
    assert!(
        symbols
            .as_array()
            .expect("exports")
            .contains(&Value::from("A"))
    );
    assert!(
        symbols
            .as_array()
            .expect("exports")
            .contains(&Value::from("B"))
    );
    let before = contents(cache.path());
    json(run(
        root.path(),
        cache.path(),
        &["--no-scan", "--fail-stale", "cycles", "--json"],
    ));
    assert_eq!(
        contents(cache.path()),
        before,
        "same-generation warm read must reuse"
    );
}

#[test]
fn incompatible_generations_refuse_strict_reads_without_writes() {
    for generation in [
        Value::Null,
        Value::from("older"),
        Value::from("loctree-structural-v1"),
        Value::from("loctree-structural-v2"),
        Value::from("loctree-structural-v3"),
        Value::from("loctree-structural-v4"),
        Value::from("loctree-structural-v4-d35-endpoint-reception"),
        Value::from("loctree-structural-v6-i04-pre-intake"),
        Value::from("loctree-structural-v2-d30-events"),
        Value::from("loctree-structural-v2-d33-html-physical-lines"),
        Value::from("future"),
        Value::from(""),
    ] {
        let (root, cache) = fixture();
        json(run(root.path(), cache.path(), &["cycles", "--json"]));
        rewrite_snapshots(cache.path(), |s| {
            if generation.is_null() {
                s["metadata"]
                    .as_object_mut()
                    .expect("metadata")
                    .remove("analysis_generation");
            } else {
                s["metadata"]["analysis_generation"] = generation.clone();
            }
        });
        let before = contents(cache.path());
        for flags in [
            vec!["--no-scan"],
            vec!["--fail-stale"],
            vec!["--no-scan", "--fail-stale"],
        ] {
            let args = [flags, vec!["cycles", "--json"]].concat();
            let out = run(root.path(), cache.path(), &args);
            assert!(!out.status.success(), "must refuse {generation}");
            assert!(
                String::from_utf8_lossy(&out.stderr).contains("analysis generation"),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(contents(cache.path()), before);
            assert!(!root.path().join(".loctree").exists());
        }
    }
}

#[test]
fn compatible_schema_patch_and_producer_changes_do_not_invalidate_analysis() {
    let (root, cache) = fixture();
    json(run(root.path(), cache.path(), &["cycles", "--json"]));
    rewrite_snapshots(cache.path(), |s| {
        s["metadata"]["schema_version"] = "0.11.999".into();
        s["metadata"]["producer_version"] = "a-different-cli-or-mcp-build".into();
    });
    // The project lock records its holder's pid, and a
    // compatible warm read serializes on that lock before trusting the
    // snapshot. The pid is coordination metadata, not analysis cache
    // content, so it stays out of the "nothing was invalidated" comparison.
    // These payloads carry no receipt of the links either. The first read
    // records it once, later reads leave everything as it is.
    json(run(root.path(), cache.path(), &["cycles", "--json"]));
    let scrub_locks = |mut files: BTreeMap<PathBuf, Vec<u8>>| {
        files.retain(|path, _| {
            !path
                .components()
                .any(|part| part.as_os_str() == "locks" || part.as_os_str() == ".store.lock")
        });
        files
    };
    let before = scrub_locks(contents(cache.path()));
    for _ in 0..2 {
        json(run(root.path(), cache.path(), &["cycles", "--json"]));
    }
    assert_eq!(scrub_locks(contents(cache.path())), before);
}

#[test]
fn another_producer_with_the_same_analysis_does_not_rebuild_the_store() {
    let (root, cache) = fixture();
    let read = || {
        let output = cargo_bin_cmd!("loct")
            .current_dir(root.path())
            .env("LOCT_CACHE_DIR", cache.path())
            .env_remove("LOCT_SNAPSHOT_JSON")
            .args(["cycles", "--json"])
            .output()
            .expect("CLI");
        json(output)
    };
    let expected = read();
    let store = contents(cache.path())
        .into_keys()
        .find(|path| path.extension().is_some_and(|ext| ext == "db"))
        .expect("checkout store");
    let metadata = || -> Value {
        let text: String = rusqlite::Connection::open(&store)
            .expect("store")
            .query_row(
                "SELECT payload_json FROM sections WHERE name = 'metadata'",
                [],
                |row| row.get(0),
            )
            .expect("metadata");
        serde_json::from_str(&text).expect("metadata JSON")
    };
    let mut other = metadata();
    other["schema_version"] = "0.11.999".into();
    other["producer_version"] = "a-different-cli-or-mcp-build".into();
    {
        let db = rusqlite::Connection::open(&store).expect("store");
        db.execute(
            "UPDATE sections SET payload_json = ?1 WHERE name = 'metadata'",
            [other.to_string()],
        )
        .expect("other producer");
        db.execute(
            "UPDATE meta SET value = '0.11.999' WHERE key = 'snapshot_schema_version'",
            [],
        )
        .expect("other schema patch");
    }
    for _ in 0..2 {
        assert_eq!(read(), expected);
        assert_eq!(metadata(), other, "the index was rebuilt");
    }
}

#[test]
fn no_scan_legacy_generation_refusal_does_not_migrate_or_create_locks() {
    let (root, cache) = fixture();
    let mut snapshot = loctree::snapshot::Snapshot::new(vec![root.path().display().to_string()]);
    let local = root.path().join(".loctree");
    std::fs::create_dir(&local).expect("legacy directory");
    // Serialize rather than save: this is a legacy local cache with no global bucket or lock.
    snapshot.metadata.git_scan_id = None;
    let mut value = serde_json::to_value(snapshot).expect("snapshot JSON");
    value["metadata"]
        .as_object_mut()
        .expect("metadata")
        .remove("analysis_generation");
    std::fs::write(local.join("snapshot.json"), value.to_string()).expect("legacy snapshot");
    let before = contents(&local);
    let out = run(
        root.path(),
        cache.path(),
        &["--no-scan", "--fail-stale", "cycles", "--json"],
    );
    assert!(!out.status.success());
    assert_eq!(contents(&local), before);
    assert!(contents(cache.path()).is_empty());
}

#[test]
fn strict_flags_cannot_be_overridden_by_fresh() {
    let (root, cache) = fixture();
    json(run(root.path(), cache.path(), &["cycles", "--json"]));
    rewrite_snapshots(cache.path(), |s| {
        s["metadata"]
            .as_object_mut()
            .expect("metadata")
            .remove("analysis_generation");
    });
    let before = contents(cache.path());
    for strict in ["--no-scan", "--fail-stale"] {
        let out = run(
            root.path(),
            cache.path(),
            &[strict, "--fresh", "cycles", "--json"],
        );
        assert!(
            !out.status.success(),
            "strict flag must prevent forced refresh"
        );
        assert_eq!(contents(cache.path()), before);
    }
}

#[test]
fn v2_warm_summary_facts_are_rebuilt_without_restamping_old_parser_facts() {
    let (root, cache) = fixture();
    std::fs::write(
        root.path().join("CHANGELOG.md"),
        "old release notes\n".repeat(2101),
    )
    .expect("large doc");
    json(run(root.path(), cache.path(), &["insights", "--json"]));
    rewrite_snapshots(cache.path(), |s| {
        s["metadata"]["analysis_generation"] = "loctree-structural-v2".into();
        // Poison parser facts as well as the generation: upgrading must parse,
        // not attach a new generation to the obsolete input behind the advice.
        for f in s["files"].as_array_mut().expect("files") {
            f["loc"] = 9999.into();
            f["exports"] = serde_json::json!([]);
        }
    });
    let old = contents(cache.path());
    let refused = run(
        root.path(),
        cache.path(),
        &["--no-scan", "insights", "--json"],
    );
    assert!(!refused.status.success(), "v2 strict read must refuse");
    assert_eq!(
        old,
        contents(cache.path()),
        "refusal must not restamp old facts"
    );
    let report = root.path().join("review.html");
    let rendered = run(
        root.path(),
        cache.path(),
        &["report", "--output", report.to_str().expect("report path")],
    );
    assert!(
        rendered.status.success(),
        "{}",
        String::from_utf8_lossy(&rendered.stderr)
    );
    let html = std::fs::read_to_string(&report).expect("regenerated HTML");
    assert!(!html.contains("Huge files detected"));
    assert!(!html.contains("Consider splitting them."));
    let rebuilt = json(run(root.path(), cache.path(), &["insights", "--json"]));
    assert!(
        !rebuilt
            .as_array()
            .expect("insights")
            .iter()
            .any(|i| i["title"].as_str().expect("title").contains("Huge")),
        "unexpected advice after report refresh: {rebuilt}"
    );
    let files = json(run(root.path(), cache.path(), &["[.files[]]"]));
    assert!(files.as_array().expect("files").iter().any(|f| {
        f["path"] == "a.ts"
            && f["loc"].as_u64().expect("LOC") < 9999
            && f["exports"]
                .as_array()
                .expect("exports")
                .iter()
                .any(|e| e["name"] == "A")
    }));
    let warm = contents(cache.path());
    let again = json(run(
        root.path(),
        cache.path(),
        &["--no-scan", "--fail-stale", "insights", "--json"],
    ));
    assert_eq!(rebuilt, again);
    assert_eq!(warm, contents(cache.path()));
}

#[test]
fn donor_generation_rebuilds_universe_generated_flags_and_channel_facts() {
    let (root, cache) = fixture();
    for (name, source) in [
        (".gitignore", "Bridge/\n"),
        ("Bridge/keep.swift", "public func keep() {}\n"),
        (
            "bridge.swift",
            "// This file was autogenerated by some hand-written code.\n// Trust me, you don't want to mess with it!\npublic func generated_api() {}\n",
        ),
        (
            "pipe.rs",
            "fn p() { let (tx, rx) = tokio::sync::mpsc::channel::<Take>(1); tx.send(take); rx.recv(); }",
        ),
    ] {
        let path = root.path().join(name);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("directories");
        std::fs::write(path, source).expect("source");
    }
    let repo = Repository::open(root.path()).expect("repo");
    let mut index = repo.index().expect("index");
    for name in [".gitignore", "Bridge/keep.swift", "bridge.swift", "pipe.rs"] {
        index.add_path(Path::new(name)).expect("force add");
    }
    index.write().expect("index");
    let tree = repo
        .find_tree(index.write_tree().expect("tree id"))
        .expect("tree");
    let parent = repo.head().expect("head").peel_to_commit().expect("parent");
    let sig = Signature::now("Fixture", "fixture@example.invalid").expect("sig");
    repo.commit(Some("HEAD"), &sig, &sig, "facts", &tree, &[&parent])
        .expect("commit");
    json(run(root.path(), cache.path(), &["pipelines", "--json"]));
    rewrite_snapshots(cache.path(), |snapshot| {
        snapshot["metadata"]["analysis_generation"] = "loctree-structural-v2".into();
        snapshot["files"]
            .as_array_mut()
            .expect("files")
            .retain(|file| file["path"] != "Bridge/keep.swift");
        for file in snapshot["files"].as_array_mut().expect("files") {
            file["is_generated"] = false.into();
            file["channel_ops"] = serde_json::json!([]);
        }
    });
    let foreign = cache.path().join("foreign-partition");
    std::fs::create_dir(&foreign).expect("foreign partition");
    std::fs::write(foreign.join("snapshot.json"), b"foreign sentinel").expect("sentinel");
    let before = contents(cache.path());
    for strict in ["--no-scan", "--fail-stale"] {
        let output = run(root.path(), cache.path(), &[strict, "pipelines", "--json"]);
        assert!(!output.status.success());
        assert_eq!(
            contents(cache.path()),
            before,
            "strict read must not relabel or write"
        );
    }
    let pipeline = json(run(root.path(), cache.path(), &["pipelines", "--json"]));
    assert_eq!(pipeline["channels"]["stats"]["observedBoth"], 1);
    let files = json(run(
        root.path(),
        cache.path(),
        &["[.files[] | {path, is_generated, channel_ops}]"],
    ));
    let files = files.as_array().expect("files");
    assert!(files.iter().any(|file| file["path"] == "Bridge/keep.swift"));
    assert!(
        files
            .iter()
            .any(|file| file["path"] == "bridge.swift" && file["is_generated"] == true)
    );
    assert_eq!(
        std::fs::read(foreign.join("snapshot.json")).expect("foreign bytes"),
        b"foreign sentinel"
    );
}

#[test]
fn channel_method_generation_refuses_and_rebuilds_precompatibility_facts() {
    for old_generation in [
        "loctree-structural-v3",
        "loctree-structural-v4",
        "loctree-structural-v4-d35-endpoint-reception",
        "loctree-structural-v6-i04-pre-intake",
    ] {
        let (root, cache) = fixture();
        std::fs::write(
            root.path().join("watch.rs"),
            "fn a() { let (tx, mut rx) = tokio::sync::watch::channel(0); tx.send(1); rx.recv(); }",
        )
        .expect("source");
        let initial = json(run(root.path(), cache.path(), &["pipelines", "--json"]));
        assert_eq!(initial["channels"]["stats"]["observedBoth"], 0);
        rewrite_snapshots(cache.path(), |snapshot| {
            snapshot["metadata"]["analysis_generation"] = old_generation.into();
            for file in snapshot["files"].as_array_mut().expect("files") {
                if old_generation == "loctree-structural-v4" {
                    // Faithful channel shape: its FileAnalysis had no channel_ops.
                    file.as_object_mut().expect("file").remove("channel_ops");
                }
                if let Some(ops) = file.get_mut("channel_ops").and_then(Value::as_array_mut) {
                    for op in ops {
                        op["inferred"] = false.into();
                    }
                }
            }
        });
        let before = contents(cache.path());
        for strict in ["--no-scan", "--fail-stale"] {
            assert!(
                !run(root.path(), cache.path(), &[strict, "pipelines", "--json"])
                    .status
                    .success()
            );
            assert_eq!(
                contents(cache.path()),
                before,
                "strict refusal cannot relabel old channel facts"
            );
        }
        let rebuilt = json(run(root.path(), cache.path(), &["pipelines", "--json"]));
        assert_eq!(rebuilt["channels"]["stats"]["observedBoth"], 0);
        assert_eq!(rebuilt["channels"]["stats"]["sendOnly"], 1);
        assert_eq!(rebuilt["channels"]["stats"]["unresolved"], 1);
    }
}
