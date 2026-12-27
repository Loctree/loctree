//! Persist one symbol graph and replay unchanged C-family files against the
//! current definition universe, including newly resolvable and ambiguous names.

use assert_cmd::cargo::cargo_bin_cmd;
use git2::{Repository, Signature};
use loctree::Snapshot;
use loctree::symbols::{OccurrenceRole, SymbolGraph};
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

struct Fixture {
    root: TempDir,
    cache: TempDir,
}

impl Fixture {
    fn new(files: &[(&str, &str)]) -> Self {
        let fixture = Self {
            root: TempDir::new().expect("project"),
            cache: TempDir::new().expect("isolated cache"),
        };
        for (path, source) in files {
            fixture.write(path, source);
        }
        let repo = Repository::init(fixture.root.path()).expect("git init");
        let mut index = repo.index().expect("index");
        for (path, _) in files {
            index.add_path(Path::new(path)).expect("add fixture");
        }
        let tree = repo
            .find_tree(index.write_tree().expect("tree id"))
            .expect("tree");
        let signature = Signature::now("Fixture", "fixture@example.invalid").expect("signature");
        repo.commit(Some("HEAD"), &signature, &signature, "fixture", &tree, &[])
            .expect("initial commit");
        fixture
    }

    fn write(&self, path: &str, source: &str) {
        let path = self.root.path().join(path);
        fs::create_dir_all(path.parent().expect("parent")).expect("source directory");
        fs::write(path, source).expect("source");
    }

    fn run(&self, args: &[&str]) -> String {
        let output = cargo_bin_cmd!("loct")
            .current_dir(self.root.path())
            .env("LOCT_CACHE_DIR", self.cache.path())
            .env("LOCT_NO_GITIGNORE", "1")
            .env("LOCT_OPEN_BROWSER", "0")
            .env_remove("LOCT_SNAPSHOT_JSON")
            .args(args)
            .output()
            .expect("loct CLI");
        assert!(
            output.status.success(),
            "loct {args:?} failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stderr).into_owned()
    }

    fn snapshot(&self) -> Snapshot {
        let export = TempDir::new().expect("export directory");
        let path = export.path().join("snapshot.json");
        self.run(&["snapshot", "export", path.to_str().expect("export path")]);
        let envelope: Value =
            serde_json::from_slice(&fs::read(path).expect("exported bytes")).expect("envelope");
        serde_json::from_value(envelope["snapshot"].clone()).expect("hydrated snapshot")
    }

    fn scan(&self, full: bool) -> Snapshot {
        if full {
            self.run(&["scan", "--full-scan"]);
        } else {
            self.run(&["scan"]);
        }
        self.snapshot()
    }

    fn scan_reusing_consumer(&self) -> Snapshot {
        let diagnostics = self.run(&["--verbose", "scan"]);
        let cached = diagnostics.lines().find_map(|line| {
            line.strip_prefix("[loctree][incremental] ")?
                .split_once(" cached,")?
                .0
                .parse::<usize>()
                .ok()
        });
        assert!(
            cached.is_some_and(|count| count > 0),
            "unchanged Consumer must be reused: {diagnostics}"
        );
        self.snapshot()
    }

    fn database(&self) -> PathBuf {
        let mut directories = vec![self.cache.path().to_path_buf()];
        let mut databases = Vec::new();
        while let Some(directory) = directories.pop() {
            for entry in fs::read_dir(directory).expect("cache directory") {
                let path = entry.expect("cache entry").path();
                if path.is_dir() {
                    directories.push(path);
                } else if path
                    .file_name()
                    .is_some_and(|name| name == loctree::snapshot_db::SNAPSHOT_DB_FILE)
                {
                    databases.push(path);
                }
            }
        }
        assert_eq!(databases.len(), 1, "one isolated checkout store");
        databases.pop().expect("snapshot database")
    }
}

fn assert_no_fragments(snapshot: &Snapshot) {
    assert!(!snapshot.files.is_empty());
    for file in &snapshot.files {
        assert!(
            file.symbol_fragment.is_none(),
            "fragment retained on {}",
            file.path
        );
    }
}

/// Compare graph facts as multisets, retaining duplicate counts. Replay metadata
/// and engine bookkeeping are intentionally outside the public graph facts.
fn graph_facts(graph: &SymbolGraph) -> Value {
    let value = serde_json::to_value(graph).expect("graph JSON");
    let mut facts = serde_json::Map::new();
    for key in ["symbols", "occurrences", "edges", "file_projection"] {
        let mut entries = value[key].as_array().expect("graph array").clone();
        if key == "file_projection" {
            for entry in &mut entries {
                for field in ["defined", "referenced"] {
                    entry[field]
                        .as_array_mut()
                        .expect("projection array")
                        .sort_by_key(Value::to_string);
                }
            }
        }
        entries.sort_by_key(Value::to_string);
        facts.insert(key.into(), Value::Array(entries));
    }
    Value::Object(facts)
}

fn consumer_references(graph: &SymbolGraph, name: &str) -> usize {
    let ids: Vec<_> = graph
        .symbols
        .iter()
        .filter(|node| node.name == name)
        .map(|node| &node.id)
        .collect();
    graph
        .occurrences
        .iter()
        .filter(|occurrence| {
            occurrence.file == Path::new("Sources/App/Consumer.swift")
                && matches!(
                    occurrence.role,
                    OccurrenceRole::Reference | OccurrenceRole::Call
                )
                && ids.contains(&&occurrence.symbol_id)
        })
        .count()
}

#[test]
fn swift_and_c_family_graph_is_persisted_once_in_sqlite() {
    let fixture = Fixture::new(&[
        (
            "Sources/App/Protocol.swift",
            "protocol Renderable {\n func render()\n}\n",
        ),
        (
            "Sources/App/Owner.swift",
            "struct Screen: Renderable {\n func render() {}\n}\n",
        ),
        ("native/value.h", "int answer(void);\n"),
        (
            "native/value.c",
            "#include \"value.h\"\nint answer(void) { return 42; }\n",
        ),
    ]);
    let snapshot = fixture.scan(true);
    assert_no_fragments(&snapshot);
    let graph = snapshot.symbol_graph.as_ref().expect("symbol graph");
    assert!(graph.symbols.iter().any(|node| node.name == "Screen"));
    assert!(graph.symbols.iter().any(|node| node.name == "answer"));
    assert!(!graph.occurrences.is_empty());
    assert!(!graph.edges.is_empty());

    let connection =
        Connection::open_with_flags(fixture.database(), OpenFlags::SQLITE_OPEN_READ_ONLY)
            .expect("read-only isolated database");
    for table in ["files", "overlapping_files"] {
        let mut statement = connection
            .prepare(&format!("SELECT payload_json FROM {table}"))
            .expect("file payloads");
        for payload in statement
            .query_map([], |row| row.get::<_, String>(0))
            .expect("file rows")
        {
            let file: Value = serde_json::from_str(&payload.expect("payload")).expect("file JSON");
            assert!(
                file.get("symbol_fragment").is_none(),
                "duplicate fragment in {table}"
            );
        }
    }
    let loaded = fixture.snapshot();
    assert_no_fragments(&loaded);
    assert_eq!(
        graph_facts(graph),
        graph_facts(loaded.symbol_graph.as_ref().expect("dedup fixture"))
    );
}

#[test]
fn incremental_graph_matches_full_scan_after_definition_universe_changes() {
    let consumer = "func consume(_ value: Target) {}\nfunc later(_ value: Future) {}\n";
    let fixture = Fixture::new(&[
        ("Sources/App/Consumer.swift", consumer),
        ("Sources/App/Definitions.swift", "struct Target {}\n"),
    ]);
    let initial = fixture.scan(true);
    assert!(
        consumer_references(
            initial.symbol_graph.as_ref().expect("dedup fixture"),
            "Target"
        ) > 0
    );
    let consumer_before = initial
        .files
        .iter()
        .find(|file| file.path.ends_with("Consumer.swift"))
        .expect("dedup fixture");
    let unchanged_hash = consumer_before.content_hash.clone();
    let unchanged_mtime = consumer_before.mtime;

    for (stage, definitions, duplicate, target_live, future_live) in [
        (
            "shifted definition ranges",
            "\n\nstruct Target {\n let count: Int\n}\n",
            None,
            true,
            false,
        ),
        (
            "renamed target",
            "struct RenamedTarget {}\n",
            None,
            false,
            false,
        ),
        (
            "formerly missing targets become defined",
            "struct Target {}\nstruct Future {}\n",
            None,
            true,
            true,
        ),
        (
            "new ambiguity",
            "struct Target {}\nstruct Future {}\n",
            Some("struct Target { let duplicate: Int }\n"),
            false,
            true,
        ),
        (
            "ambiguity removed",
            "struct Target {}\nstruct Future {}\n",
            None,
            true,
            true,
        ),
        ("definitions deleted", "", None, false, false),
    ] {
        if definitions.is_empty() {
            fs::remove_file(fixture.root.path().join("Sources/App/Definitions.swift"))
                .expect("remove definitions");
        } else {
            fixture.write("Sources/App/Definitions.swift", definitions);
        }
        let duplicate_path = fixture.root.path().join("Sources/App/Duplicate.swift");
        if let Some(source) = duplicate {
            fixture.write("Sources/App/Duplicate.swift", source);
        } else if duplicate_path.exists() {
            fs::remove_file(duplicate_path).expect("remove duplicate");
        }
        let incremental = fixture.scan_reusing_consumer();
        assert_no_fragments(&incremental);
        let unchanged = incremental
            .files
            .iter()
            .find(|file| file.path.ends_with("Consumer.swift"))
            .expect("dedup fixture");
        assert_eq!(unchanged.content_hash, unchanged_hash, "{stage}");
        assert_eq!(unchanged.mtime, unchanged_mtime, "{stage}");
        let graph = incremental
            .symbol_graph
            .as_ref()
            .expect("incremental graph");
        assert_eq!(
            consumer_references(graph, "Target") > 0,
            target_live,
            "{stage}"
        );
        assert_eq!(
            consumer_references(graph, "Future") > 0,
            future_live,
            "{stage}"
        );
        let full = fixture.scan(true);
        assert_eq!(
            graph_facts(graph),
            graph_facts(full.symbol_graph.as_ref().expect("full graph")),
            "{stage}: incremental facts must equal a full rescan"
        );
    }
}

#[test]
fn legacy_graph_without_replay_reparses_unchanged_uppercase_c_family_paths() {
    let fixture = Fixture::new(&[
        ("native/API.H", "int compute(int value);\n"),
        (
            "native/Source.CPP",
            "#include \"API.H\"\nint compute(int value) { return value + 1; }\n",
        ),
    ]);
    let initial = fixture.scan(true);
    assert_no_fragments(&initial);
    let initial_graph = initial.symbol_graph.as_ref().expect("C-family graph");
    assert!(
        initial_graph
            .symbols
            .iter()
            .any(|node| node.name == "compute")
    );
    assert!(
        initial_graph.symbols.iter().any(|node| {
            node.file
                .as_ref()
                .is_some_and(|path| path == Path::new("native/Source.CPP"))
        }),
        "uppercase source extensions must be analyzed"
    );

    // Model a producer with final graph facts but no raw syntax replay. Editing
    // only this section leaves source hashes, mtimes and the reuse fence intact.
    let connection = Connection::open(fixture.database()).expect("isolated legacy fixture");
    let payload: String = connection
        .query_row(
            "SELECT payload_json FROM sections WHERE name = 'symbol_graph'",
            [],
            |row| row.get(0),
        )
        .expect("stored graph");
    let mut legacy: Value = serde_json::from_str(&payload).expect("graph payload");
    assert!(
        legacy
            .as_object_mut()
            .expect("graph object")
            .remove("syntax_replay")
            .is_some(),
        "fresh scans must produce syntax replay"
    );
    assert_eq!(
        connection
            .execute(
                "UPDATE sections SET payload_json = ?1 WHERE name = 'symbol_graph'",
                [serde_json::to_string(&legacy).expect("legacy graph")],
            )
            .expect("remove replay from isolated fixture"),
        1
    );
    drop(connection);

    let incremental = fixture.scan(false);
    assert_no_fragments(&incremental);
    let graph = incremental.symbol_graph.as_ref().expect("reparsed graph");
    assert_eq!(graph_facts(graph), graph_facts(initial_graph));
    for before in &initial.files {
        let unchanged = incremental
            .files
            .iter()
            .find(|file| file.path == before.path)
            .expect("unchanged file");
        assert_eq!(unchanged.content_hash, before.content_hash);
        assert_eq!(unchanged.mtime, before.mtime);
    }
    let full = fixture.scan(true);
    assert_eq!(
        graph_facts(graph),
        graph_facts(full.symbol_graph.as_ref().expect("full graph"))
    );
}

#[test]
fn candidate_only_graph_replays_when_first_definition_is_added() {
    let fixture = Fixture::new(&[("Sources/App/Consumer.swift", "Future()\n")]);
    let initial = fixture.scan(true);
    assert_no_fragments(&initial);
    let initial_graph = initial
        .symbol_graph
        .as_ref()
        .expect("unbound candidates retain a replayable graph");
    assert!(initial_graph.symbols.is_empty());
    assert!(initial_graph.occurrences.is_empty());
    assert_eq!(consumer_references(initial_graph, "Future"), 0);

    fixture.write("Sources/App/Definitions.swift", "struct Future {}\n");
    let incremental = fixture.scan(false);
    assert_no_fragments(&incremental);
    let graph = incremental
        .symbol_graph
        .as_ref()
        .expect("newly bound graph");
    assert!(consumer_references(graph, "Future") > 0);
    let full = fixture.scan(true);
    assert_eq!(
        graph_facts(graph),
        graph_facts(full.symbol_graph.as_ref().expect("full graph"))
    );
}
