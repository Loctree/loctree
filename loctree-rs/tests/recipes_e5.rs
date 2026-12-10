//! E5 recipe tests — Loctree engine TDD fleet, 2026-09-26.
//!
//! Covers the findings whose fix lives inside `scan_roots`'s multi-file
//! pipeline (G1, G4.2, G6, G8-cross-language) and therefore can't be
//! exercised as a same-crate inline unit test the way the single-file
//! findings (G7, G9, H9, F2a, H10) are. These run the real `loct` binary
//! end-to-end against small purpose-built fixtures, mirroring the
//! conventions already proven in `tests/e2e_cli.rs`.
//!
//! 𝚅𝚒𝚋𝚎𝚌𝚛𝚊𝚏𝚝𝚎𝚍. with AI Agents by Vetcoders (c)2024-2026 LibraxisAI

use assert_cmd::Command;
use assert_cmd::cargo::cargo_bin_cmd;
use serde_json::Value;
use std::path::PathBuf;
use tempfile::TempDir;

/// Binary-wide fallback cache so no test command ever writes fixture
/// snapshots into the operator-global cache. Mirrors
/// `tests/e2e_cli.rs::test_cache_dir`.
fn test_cache_dir() -> &'static std::path::Path {
    static CACHE: std::sync::LazyLock<TempDir> =
        std::sync::LazyLock::new(|| TempDir::new().expect("shared test cache dir"));
    CACHE.path()
}

fn fixtures_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

/// Get a command pointing to the `loct` binary, isolated cache + non-git
/// root allowance. Mirrors `tests/e2e_cli.rs::loct`.
fn loct() -> Command {
    let mut cmd = cargo_bin_cmd!("loct");
    cmd.env("LOCT_OPEN_BROWSER", "0");
    cmd.env("LOCT_CACHE_DIR", test_cache_dir());
    cmd.env(loctree::snapshot::LOCT_ALLOW_NON_GIT_ROOT_ENV, "1");
    cmd
}

/// Run `loct [.edges[]]` in `fixture` and return the parsed edge array.
///
/// Wrapped in `[...]` rather than a bare `.edges`: the existing e2e suite
/// (`tests/e2e_cli.rs`) only ever exercises this query engine through that
/// exact bracketed-streaming shape (`[.edges[] | select(...)] | length`) or
/// plain scalar/dotted paths (`.metadata.file_count`); a bare top-level
/// array field with no proven precedent is a needless risk when this
/// equivalent, already-proven shape is available.
fn snapshot_edges(fixture: &std::path::Path) -> Vec<Value> {
    let cache = TempDir::new().expect("temp cache");
    let output = loct()
        .current_dir(fixture)
        .env("LOCT_CACHE_DIR", cache.path())
        .arg("[.edges[]]")
        .assert()
        .success()
        .get_output()
        .clone();
    let edges: Value = serde_json::from_slice(&output.stdout).expect("[.edges[]] must be JSON");
    edges.as_array().cloned().unwrap_or_default()
}

fn edge_str<'a>(edge: &'a Value, key: &str) -> Option<&'a str> {
    edge.get(key).and_then(Value::as_str)
}

/// G1: `crate::foo::bar()` with no `use` statement must still surface as a
/// caller edge — path-qualified calls previously never became edges because
/// the import-edge loop only looks at `analysis.imports` (empty here; there
/// is nothing to `use`).
#[test]
fn g1_rust_path_qualified_call_becomes_a_call_edge() {
    let fixture = fixtures_path().join("recipes_e5_rust_call");
    let edges = snapshot_edges(&fixture);

    let hit = edges.iter().find(|e| {
        edge_str(e, "label") == Some("call")
            && edge_str(e, "from") == Some("app/caller.rs")
            && edge_str(e, "to") == Some("app/foo.rs")
    });
    assert!(
        hit.is_some(),
        "expected a call edge app/caller.rs -> app/foo.rs for `crate::foo::bar()`, got edges: {edges:#?}"
    );
}

/// G4.2: `pub use crate::text::GlyphCache;` must resolve to the defining
/// file. The reexport-resolution match in `root_scan.rs` had no "rs" arm,
/// so `ReexportEntry.resolved` (and the corresponding "reexport" graph edge)
/// stayed `None`/absent forever for every Rust `pub use`.
#[test]
fn g4_2_rust_pub_use_reexport_resolves_to_defining_file() {
    let fixture = fixtures_path().join("recipes_e5_rust_reexport");
    let edges = snapshot_edges(&fixture);

    let hit = edges.iter().find(|e| {
        edge_str(e, "label") == Some("reexport")
            && edge_str(e, "from") == Some("app/lib.rs")
            && edge_str(e, "to") == Some("app/text.rs")
    });
    assert!(
        hit.is_some(),
        "expected a reexport edge app/lib.rs -> app/text.rs for `pub use text::GlyphCache;`, got edges: {edges:#?}"
    );
}

/// G6: every zig import edge's `to` must be root-relative like every other
/// resolver's output (JS/TS, Python, Rust) — `resolve_zig_import` used to
/// return the OS-canonical *absolute* path, making the edge invisible to
/// impact/cycles' root-relative-keyed lookups. Uses the existing
/// `zig_project` fixture (main.zig -> helpers.zig), read-only.
#[test]
fn g6_zig_import_edges_are_root_relative() {
    let fixture = fixtures_path().join("zig_project");
    let edges = snapshot_edges(&fixture);

    let zig_edges: Vec<&Value> = edges
        .iter()
        .filter(|e| edge_str(e, "to").is_some_and(|to| to.ends_with(".zig")))
        .collect();
    assert!(
        !zig_edges.is_empty(),
        "expected at least one zig->zig edge from the fixture, got edges: {edges:#?}"
    );
    for edge in &zig_edges {
        let to = edge_str(edge, "to").unwrap_or_default();
        assert!(
            !to.starts_with('/'),
            "zig edge target must be root-relative (like every other resolver), got: {to:?} in {edge:?}"
        );
    }
}

/// G8 (cross-language half): a Swift `import Foundation` (a bare usage of
/// the word "Foundation") must never wire an `implicit_symbol` edge to an
/// unrelated Python `class Foundation` living elsewhere in the repo. Before
/// the language filter, the exporter-count guard counted exporters across
/// ALL languages, so a name with exactly one exporter anywhere (regardless
/// of language) looked "unambiguous" even when that one exporter was in a
/// different language than the usage site.
#[test]
fn g8_cross_language_implicit_symbol_edge_is_rejected() {
    let fixture = fixtures_path().join("recipes_e5_swift_python_cross_lang");
    let edges = snapshot_edges(&fixture);

    let bad_edge = edges.iter().find(|e| {
        edge_str(e, "label") == Some("implicit_symbol")
            && edge_str(e, "from") == Some("App.swift")
            && edge_str(e, "to") == Some("app.py")
    });
    assert!(
        bad_edge.is_none(),
        "must not create a cross-language implicit_symbol edge Swift -> Python, got edges: {edges:#?}"
    );
}

/// N02 (audit 2026-09-27, P0): a bare-name mention must never become a
/// `call` edge. `widget` in the fixture is a plain local binding; the only
/// exporter of that name is a Python file. The old pass trusted "exactly one
/// global exporter" with no language or call-shape check, wiring
/// caller.rs -> widget.py out of nothing.
#[test]
fn g1_bare_identifier_never_becomes_a_cross_language_call_edge() {
    let fixture = fixtures_path().join("recipes_e5_rust_call_negative");
    let edges = snapshot_edges(&fixture);

    let bogus: Vec<&Value> = edges
        .iter()
        .filter(|e| {
            edge_str(e, "label") == Some("call") && edge_str(e, "from") == Some("app/caller.rs")
        })
        .collect();
    assert!(
        bogus.is_empty(),
        "a bare local identifier must not produce call edges, got: {bogus:#?}"
    );
}

/// N02 (audit 2026-09-27, P0): a path-qualified call whose leaf name has
/// SEVERAL same-language exporters is still resolvable — the qualifier says
/// which file. `crate::diff::analyze()` must wire caller.rs -> diff.rs and
/// never caller.rs -> perf.rs, even though both export `analyze`.
#[test]
fn g1_qualified_call_with_homonyms_resolves_via_qualifier() {
    let fixture = fixtures_path().join("recipes_e5_rust_call_homonyms");
    let edges = snapshot_edges(&fixture);

    let to_diff = edges.iter().any(|e| {
        edge_str(e, "label") == Some("call")
            && edge_str(e, "from") == Some("app/caller.rs")
            && edge_str(e, "to") == Some("app/diff.rs")
    });
    let to_perf = edges.iter().any(|e| {
        edge_str(e, "label") == Some("call")
            && edge_str(e, "from") == Some("app/caller.rs")
            && edge_str(e, "to") == Some("app/perf.rs")
    });
    assert!(
        to_diff,
        "qualified call must resolve the homonym to diff.rs, got edges: {edges:#?}"
    );
    assert!(
        !to_perf,
        "qualified call must never also guess the OTHER homonym exporter (perf.rs), got edges: {edges:#?}"
    );
}

fn rust_call_identity_fixture() -> TempDir {
    let fixture = TempDir::new().expect("fixture");
    for (path, source) in [
        (
            "Cargo.toml",
            "[workspace]\nmembers = ['engine', 'lsp']\nresolver = '2'\n",
        ),
        (
            "engine/Cargo.toml",
            "[package]\nname = 'engine'\nversion = '0.1.0'\nedition = '2024'\n",
        ),
        (
            "lsp/Cargo.toml",
            "[package]\nname = 'lsp'\nversion = '0.1.0'\nedition = '2024'\n[dependencies]\nengine = { path = '../engine' }\n",
        ),
        (
            "engine/src/lib.rs",
            "pub mod semantic;\npub mod api;\npub mod other;\npub mod callers;\n",
        ),
        (
            "engine/src/semantic.rs",
            "pub struct Classifier;\npub fn classify() {}\n",
        ),
        (
            "engine/src/api/mod.rs",
            "pub mod nested;\npub mod worker;\n",
        ),
        (
            "engine/src/api/nested.rs",
            "pub fn leaf() {}\npub fn shared() {}\n",
        ),
        (
            "engine/src/api/worker.rs",
            "pub struct Worker;\nimpl Worker {\n    pub fn execute() {}\n}\n",
        ),
        (
            "engine/src/other.rs",
            "pub fn shared() {}\npub fn unique_wrong_namespace() {}\npub struct Other;\nimpl Other {\n    pub fn execute() {}\n}\n",
        ),
        (
            "lsp/src/lib.rs",
            "pub mod backend;\npub mod api;\npub mod callers;\n",
        ),
        (
            "lsp/src/backend.rs",
            "pub struct Backend;\nimpl Backend {\n    pub fn semantic() {}\n}\n",
        ),
        ("lsp/src/api/mod.rs", "pub mod nested;\n"),
        (
            "lsp/src/api/nested.rs",
            "pub fn leaf() {}\npub fn shared() {}\n",
        ),
        (
            "lsp/src/callers.rs",
            "pub fn run() {\n    engine::api::nested::shared();\n    crate::api::nested::leaf();\n}\n",
        ),
        (
            "engine/src/callers/mod.rs",
            "pub mod mentions;\npub mod qualified;\npub mod aliases;\npub mod uncertain;\npub mod scoped;\npub mod ambiguous;\n",
        ),
        (
            "engine/src/callers/mentions.rs",
            r##"use crate::semantic::Classifier;
// crate::backend::semantic();
/* crate::backend::semantic(); */
#[cfg_attr(any(), crate::backend::semantic())]
pub fn mentions(_: Option<crate::semantic::Classifier>) {
    let _ = "crate::backend::semantic()";
    let _ = r#"crate::backend::semantic()"#;
    crate::semantic::classify();
}
"##,
        ),
        (
            "engine/src/callers/qualified.rs",
            "pub fn run() {\n    crate::api::nested::leaf();\n    crate::api::nested::shared();\n    crate::api::worker::Worker::execute();\n}\n",
        ),
        (
            "engine/src/callers/aliases.rs",
            "use crate::api as renamed;\nuse crate::api::worker::Worker as Runner;\npub fn run() {\n    renamed::nested::leaf();\n    Runner::execute();\n}\n",
        ),
        (
            "engine/src/callers/uncertain.rs",
            "pub fn run() {\n    missing::semantic();\n    missing::unique_wrong_namespace();\n    crate::api::missing::unique_wrong_namespace();\n    crate::api::nested::Worker::execute();\n    foreign::python_only();\n    foreign::typescript_only();\n}\n",
        ),
        (
            "engine/src/callers/scoped.rs",
            "pub fn local_alias() {\n    use crate::api as renamed;\n    let _brace = '}';\n    renamed::nested::leaf();\n}\npub fn out_of_scope() {\n    renamed::worker::Worker::execute();\n}\n",
        ),
        (
            "engine/src/callers/ambiguous.rs",
            "use crate::api as renamed;\nuse crate::other as renamed;\npub fn ambiguous() {\n    renamed::nested::leaf();\n}\n",
        ),
        ("names.py", "def python_only():\n    pass\n"),
        ("names.ts", "export function typescript_only() {}\n"),
    ] {
        let path = fixture.path().join(path);
        std::fs::create_dir_all(path.parent().expect("fixture parent")).expect("fixture directory");
        std::fs::write(path, source).expect("fixture source");
    }
    fixture
}

#[test]
fn g1_module_mentions_do_not_fabricate_reverse_cross_crate_calls() {
    let fixture = rust_call_identity_fixture();
    let edges = snapshot_edges(fixture.path());
    let caller = "engine/src/callers/mentions.rs";
    let targets: Vec<_> = edges
        .iter()
        .filter(|e| edge_str(e, "from") == Some(caller))
        .map(|e| edge_str(e, "to").expect("edge target"))
        .collect();
    assert!(
        targets.contains(&"engine/src/semantic.rs"),
        "real semantic dependency: {edges:#?}"
    );
    assert!(
        !targets.contains(&"lsp/src/backend.rs"),
        "module token is not Backend::semantic(): {edges:#?}"
    );
}

#[test]
fn g1_calls_resolve_exact_crate_module_and_receiver_identity() {
    let fixture = rust_call_identity_fixture();
    let edges = snapshot_edges(fixture.path());
    for (caller, expected) in [
        (
            "engine/src/callers/qualified.rs",
            vec!["engine/src/api/nested.rs", "engine/src/api/worker.rs"],
        ),
        (
            "engine/src/callers/aliases.rs",
            vec![
                "engine/src/api/mod.rs",
                "engine/src/api/nested.rs",
                "engine/src/api/worker.rs",
            ],
        ),
        (
            "lsp/src/callers.rs",
            vec!["engine/src/api/nested.rs", "lsp/src/api/nested.rs"],
        ),
    ] {
        let mut targets: Vec<_> = edges
            .iter()
            .filter(|e| edge_str(e, "from") == Some(caller))
            .map(|e| edge_str(e, "to").expect("edge target"))
            .collect();
        targets.sort_unstable();
        targets.dedup();
        assert_eq!(
            targets, expected,
            "wrong target identity for {caller}: {edges:#?}"
        );
    }
}

#[test]
fn g1_unresolved_namespaces_and_foreign_namesakes_stay_uncertain() {
    let fixture = rust_call_identity_fixture();
    let edges = snapshot_edges(fixture.path());
    let targets: Vec<_> = edges
        .iter()
        .filter(|e| edge_str(e, "from") == Some("engine/src/callers/uncertain.rs"))
        .collect();
    assert!(
        targets.is_empty(),
        "unresolved calls must not guess exporters: {targets:#?}"
    );
}

#[test]
fn g1_function_local_module_alias_does_not_escape_its_scope() {
    let fixture = rust_call_identity_fixture();
    let edges = snapshot_edges(fixture.path());
    let mut targets: Vec<_> = edges
        .iter()
        .filter(|e| {
            edge_str(e, "from") == Some("engine/src/callers/scoped.rs")
                && edge_str(e, "label") == Some("call")
        })
        .map(|e| edge_str(e, "to").expect("edge target"))
        .collect();
    targets.sort_unstable();
    assert_eq!(targets, vec!["engine/src/api/nested.rs"], "{edges:#?}");
}

#[test]
fn g1_ambiguous_module_alias_does_not_choose_a_global_exporter() {
    let fixture = rust_call_identity_fixture();
    let edges = snapshot_edges(fixture.path());
    assert!(
        !edges.iter().any(
            |e| edge_str(e, "from") == Some("engine/src/callers/ambiguous.rs")
                && edge_str(e, "label") == Some("call")
        ),
        "{edges:#?}"
    );
}

fn caller_edge_targets<'a>(edges: &'a [Value], caller: &str) -> Vec<&'a str> {
    let mut targets: Vec<_> = edges
        .iter()
        .filter(|edge| edge_str(edge, "from") == Some(caller))
        .map(|edge| edge_str(edge, "to").expect("edge target"))
        .collect();
    targets.sort_unstable();
    targets.dedup();
    targets
}

/// Own fixture for leaf-module item calls. Does not share
/// `rust_call_identity_fixture`.
///
/// `api/worker.rs` is a leaf file: nothing declares `api/worker/` as a
/// submodule directory. `helper` and `Config` live in that file, next to
/// sibling modules `api/helper.rs` and `api/config.rs`. `store.rs` does
/// declare `pub mod entry`, backed by `store/entry.rs`.
///
/// These tests were not executed when they were added. Predicted failures
/// of the resolver as it stands, not a measured red/green result:
/// - `g1_leaf_helper_call_targets_worker_file_not_sibling_helper` — every
///   filesystem. The item name `helper` is also the sibling file name.
/// - `g1_leaf_config_new_targets_worker_file_not_sibling_config` —
///   case-insensitive filesystems only. See that test.
/// - `g1_store_entry_kventry_new_targets_entry_file` — not an expected
///   failure. `store/` is a real submodule directory (G4.4).
fn rust_leaf_sibling_call_fixture() -> TempDir {
    let fixture = TempDir::new().expect("fixture");
    for (path, source) in [
        (
            "Cargo.toml",
            "[package]\nname = 'leaf_module_items'\nversion = '0.1.0'\nedition = '2021'\n",
        ),
        (
            "src/lib.rs",
            "pub mod api;\npub mod callers;\npub mod store;\n",
        ),
        (
            "src/api/mod.rs",
            "pub mod config;\npub mod helper;\npub mod worker;\n",
        ),
        (
            "src/api/worker.rs",
            "pub fn helper() {}\npub struct Config;\nimpl Config {\n    pub fn new() {}\n}\n",
        ),
        ("src/api/helper.rs", "pub fn helper() {}\n"),
        ("src/api/config.rs", "pub struct Unrelated;\n"),
        ("src/store.rs", "pub mod entry;\n"),
        (
            "src/store/entry.rs",
            "pub struct KvEntry;\nimpl KvEntry {\n    pub fn new() {}\n}\n",
        ),
        (
            "src/callers/mod.rs",
            "pub mod config_sibling;\npub mod helper_sibling;\npub mod store_entry;\n",
        ),
        (
            "src/callers/helper_sibling.rs",
            "pub fn run() {\n    crate::api::worker::helper();\n}\n",
        ),
        (
            "src/callers/config_sibling.rs",
            "pub fn run() {\n    crate::api::worker::Config::new();\n}\n",
        ),
        (
            "src/callers/store_entry.rs",
            "pub fn run() {\n    crate::store::entry::KvEntry::new();\n}\n",
        ),
    ] {
        let path = fixture.path().join(path);
        std::fs::create_dir_all(path.parent().expect("fixture parent")).expect("fixture directory");
        std::fs::write(path, source).expect("fixture source");
    }
    fixture
}

#[test]
fn g1_leaf_helper_call_targets_worker_file_not_sibling_helper() {
    let fixture = rust_leaf_sibling_call_fixture();
    let edges = snapshot_edges(fixture.path());
    let caller = "src/callers/helper_sibling.rs";
    assert_eq!(
        caller_edge_targets(&edges, caller),
        vec!["src/api/worker.rs"],
        "crate::api::worker::helper() must edge to worker.rs and not helper.rs: {edges:#?}"
    );
}

/// `Config::new` is an item of the leaf file `api/worker.rs`.
///
/// This can fail only on a case-insensitive filesystem. After `worker`
/// resolves to `api/worker.rs` and no `api/worker/` directory exists, the
/// next segment is probed as `api/Config.rs`. On a case-insensitive volume
/// that path is the sibling `api/config.rs`, so the call is not attributed
/// to `worker.rs`. On a case-sensitive filesystem `api/Config.rs` is absent,
/// the segment stays an item of `worker.rs`, and the edge is already
/// `src/api/worker.rs`.
#[test]
fn g1_leaf_config_new_targets_worker_file_not_sibling_config() {
    let fixture = rust_leaf_sibling_call_fixture();
    let edges = snapshot_edges(fixture.path());
    let caller = "src/callers/config_sibling.rs";
    assert_eq!(
        caller_edge_targets(&edges, caller),
        vec!["src/api/worker.rs"],
        "crate::api::worker::Config::new() must edge to worker.rs and not config.rs: {edges:#?}"
    );
}

#[test]
fn g1_store_entry_kventry_new_targets_entry_file() {
    let fixture = rust_leaf_sibling_call_fixture();
    let edges = snapshot_edges(fixture.path());
    let caller = "src/callers/store_entry.rs";
    assert_eq!(
        caller_edge_targets(&edges, caller),
        vec!["src/store/entry.rs"],
        "crate::store::entry::KvEntry::new() must edge to store/entry.rs: {edges:#?}"
    );
}

fn write_fixture(files: &[(&str, &str)]) -> TempDir {
    let fixture = TempDir::new().expect("fixture");
    for (rel, source) in files {
        let path = fixture.path().join(rel);
        std::fs::create_dir_all(path.parent().expect("fixture parent")).expect("fixture directory");
        std::fs::write(path, source).expect("fixture source");
    }
    fixture
}

fn cargo_lib(name: &str) -> String {
    format!(
        "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\npath = \"lib.rs\"\n"
    )
}

fn assert_exact_edge_targets(edges: &[Value], from: &str, expected: &[&str]) {
    assert_eq!(
        caller_edge_targets(edges, from),
        expected,
        "{from}: {edges:#?}"
    );
}

/// The defining file is required. The re-exporting file may remain, and no
/// other target may.
fn assert_definition_edge(edges: &[Value], from: &str, defining: &str, reexport: &str) {
    let targets = caller_edge_targets(edges, from);
    let mut both = vec![defining, reexport];
    both.sort_unstable();
    both.dedup();
    assert!(
        targets == [defining] || targets == both.as_slice(),
        "{from} must edge to {defining}; {reexport} may stay; got {targets:?} from {edges:#?}"
    );
}

fn impact_consumer_files(fixture: &std::path::Path, target: &str) -> Vec<String> {
    let cache = TempDir::new().expect("impact cache");
    loct()
        .current_dir(fixture)
        .env("LOCT_CACHE_DIR", cache.path())
        .arg("scan")
        .assert()
        .success();
    let stdout = loct()
        .current_dir(fixture)
        .env("LOCT_CACHE_DIR", cache.path())
        .args(["impact", target, "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let stdout = String::from_utf8(stdout).expect("impact utf-8");
    let json_start = stdout.find('{').expect("impact json object");
    let json: Value = serde_json::from_str(&stdout[json_start..]).expect("impact --json");
    json["direct_consumers"]
        .as_array()
        .expect("direct_consumers")
        .iter()
        .filter_map(|entry| {
            entry
                .get("file")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .collect()
}

/// `history.rs` declares `audio_retention` with `#[path]` and has no
/// `history/` directory. `item.rs` is a sibling module, not that path.
fn g6_path_history_fixture() -> TempDir {
    let cargo = cargo_lib("g6_path_history");
    write_fixture(&[
        ("Cargo.toml", cargo.as_str()),
        (
            "lib.rs",
            "pub mod state;\npub mod use_lease;\npub mod call_lease;\npub mod field_lease;\npub mod leaf_item;\n",
        ),
        ("state/mod.rs", "pub mod history;\npub mod item;\n"),
        (
            "state/history.rs",
            "#[path = \"audio_retention.rs\"]\npub mod audio_retention;\n\npub struct Item;\nimpl Item {\n    pub fn new() {}\n}\n",
        ),
        (
            "state/audio_retention.rs",
            "pub struct Lease;\nimpl Lease {\n    pub fn acquire() {}\n}\n",
        ),
        ("state/item.rs", "pub fn unrelated() {}\n"),
        (
            "use_lease.rs",
            "use crate::state::history::audio_retention::Lease;\n\npub fn touch(lease: Lease) {\n    let _ = lease;\n}\n",
        ),
        (
            "call_lease.rs",
            "pub fn run() {\n    crate::state::history::audio_retention::Lease::acquire();\n}\n",
        ),
        (
            "field_lease.rs",
            "pub struct Holder {\n    pub lease: Option<crate::state::history::audio_retention::Lease>,\n}\n",
        ),
        (
            "leaf_item.rs",
            "pub fn run() {\n    crate::state::history::Item::new();\n}\n",
        ),
    ])
}

#[test]
fn g6_path_use_reaches_declared_file() {
    let fixture = g6_path_history_fixture();
    let edges = snapshot_edges(fixture.path());
    assert_exact_edge_targets(&edges, "use_lease.rs", &["state/audio_retention.rs"]);
}

#[test]
fn g6_path_call_reaches_declared_file() {
    let fixture = g6_path_history_fixture();
    let edges = snapshot_edges(fixture.path());
    assert_exact_edge_targets(&edges, "call_lease.rs", &["state/audio_retention.rs"]);
}

#[test]
fn g6_path_field_reaches_declared_file() {
    let fixture = g6_path_history_fixture();
    let edges = snapshot_edges(fixture.path());
    assert_exact_edge_targets(&edges, "field_lease.rs", &["state/audio_retention.rs"]);
}

#[test]
fn g6_path_impact_lists_declared_consumer() {
    let fixture = g6_path_history_fixture();
    let consumers = impact_consumer_files(fixture.path(), "state/audio_retention.rs");
    for caller in ["use_lease.rs", "call_lease.rs", "field_lease.rs"] {
        assert!(
            consumers.iter().any(|file| file == caller),
            "{caller} must be a direct consumer of state/audio_retention.rs, got {consumers:?}"
        );
    }
}

#[test]
fn g6_path_renamed_module_skips_decoy_sibling() {
    let cargo = cargo_lib("g6_path_rename");
    let fixture = write_fixture(&[
        ("Cargo.toml", cargo.as_str()),
        ("lib.rs", "pub mod engine;\npub mod caller;\n"),
        (
            "engine.rs",
            "#[path = \"impl_detail.rs\"]\npub mod detail;\n",
        ),
        ("impl_detail.rs", "pub fn run() {}\n"),
        ("detail.rs", "pub fn run() {}\n"),
        (
            "caller.rs",
            "pub fn go() {\n    crate::engine::detail::run();\n}\n",
        ),
    ]);
    let edges = snapshot_edges(fixture.path());
    assert_exact_edge_targets(&edges, "caller.rs", &["impl_detail.rs"]);
}

#[test]
fn g6_path_other_directory_reaches_declared_file() {
    let cargo = cargo_lib("g6_path_dir");
    let fixture = write_fixture(&[
        ("Cargo.toml", cargo.as_str()),
        ("lib.rs", "pub mod ledger;\npub mod caller;\n"),
        ("ledger.rs", "#[path = \"parts/slot.rs\"]\nmod slot;\n"),
        ("parts/slot.rs", "pub fn fill() {}\n"),
        (
            "caller.rs",
            "pub fn go() {\n    crate::ledger::slot::fill();\n}\n",
        ),
    ]);
    let edges = snapshot_edges(fixture.path());
    assert_exact_edge_targets(&edges, "caller.rs", &["parts/slot.rs"]);
}

#[test]
fn g6_path_leaf_item_stays_on_declaring_file() {
    let fixture = g6_path_history_fixture();
    let edges = snapshot_edges(fixture.path());
    assert_exact_edge_targets(&edges, "leaf_item.rs", &["state/history.rs"]);
}

fn g6_glob_file_parent_fixture() -> TempDir {
    let cargo = cargo_lib("g6_glob_file");
    write_fixture(&[
        ("Cargo.toml", cargo.as_str()),
        ("lib.rs", "pub mod ledger;\n"),
        (
            "ledger.rs",
            "#[path = \"ledger/slot_ops.rs\"]\nmod slot_ops;\n#[path = \"ledger/reducer.rs\"]\nmod reducer;\n",
        ),
        ("ledger/slot_ops.rs", "pub fn preserve() {}\n"),
        (
            "ledger/reducer.rs",
            "use super::*;\n\npub fn run() {\n    slot_ops::preserve();\n}\n",
        ),
    ])
}

fn g6_glob_mod_rs_parent_fixture() -> TempDir {
    let cargo = cargo_lib("g6_glob_mod");
    write_fixture(&[
        ("Cargo.toml", cargo.as_str()),
        ("lib.rs", "pub mod ledger;\n"),
        (
            "ledger/mod.rs",
            "#[path = \"slot_ops.rs\"]\nmod slot_ops;\n#[path = \"reducer.rs\"]\nmod reducer;\n",
        ),
        ("ledger/slot_ops.rs", "pub fn preserve() {}\n"),
        (
            "ledger/reducer.rs",
            "use super::*;\n\npub fn run() {\n    slot_ops::preserve();\n}\n",
        ),
    ])
}

#[test]
fn g6_glob_file_parent_reaches_path_target() {
    let fixture = g6_glob_file_parent_fixture();
    let edges = snapshot_edges(fixture.path());
    assert_exact_edge_targets(&edges, "ledger/reducer.rs", &["ledger/slot_ops.rs"]);
}

#[test]
fn g6_glob_mod_rs_parent_reaches_path_target() {
    let fixture = g6_glob_mod_rs_parent_fixture();
    let edges = snapshot_edges(fixture.path());
    assert_exact_edge_targets(&edges, "ledger/reducer.rs", &["ledger/slot_ops.rs"]);
}

#[test]
fn g6_glob_parent_import_reaches_snapshot() {
    let cargo = cargo_lib("g6_glob_import");
    let fixture = write_fixture(&[
        ("Cargo.toml", cargo.as_str()),
        ("lib.rs", "pub mod snapshot;\npub mod watch;\n"),
        ("snapshot.rs", "pub fn build() {}\n"),
        (
            "watch.rs",
            "use crate::snapshot;\n#[path = \"watch_tests.rs\"]\nmod watch_tests;\n",
        ),
        (
            "watch_tests.rs",
            "use super::*;\n\npub fn run() {\n    snapshot::build();\n}\n",
        ),
    ]);
    let edges = snapshot_edges(fixture.path());
    assert_exact_edge_targets(&edges, "watch_tests.rs", &["snapshot.rs"]);
}

#[test]
fn g6_glob_impact_lists_glob_consumer() {
    let fixture = g6_glob_file_parent_fixture();
    let consumers = impact_consumer_files(fixture.path(), "ledger/slot_ops.rs");
    assert!(
        consumers.iter().any(|file| file == "ledger/reducer.rs"),
        "reducer.rs must be a direct consumer of ledger/slot_ops.rs, got {consumers:?}"
    );
}

#[test]
fn g6_glob_undeclared_sibling_is_not_a_target() {
    let cargo = cargo_lib("g6_glob_negative");
    let fixture = write_fixture(&[
        ("Cargo.toml", cargo.as_str()),
        ("lib.rs", "pub mod child;\n"),
        (
            "child.rs",
            "use super::*;\nuse other_crate::decoy;\n\npub fn run() {\n    decoy::run();\n}\n",
        ),
        ("decoy.rs", "pub fn run() {}\n"),
    ]);
    let edges = snapshot_edges(fixture.path());
    let targets = caller_edge_targets(&edges, "child.rs");
    assert!(
        targets.iter().all(|target| *target == "lib.rs"),
        "decoy.rs is not declared by the parent; only lib.rs may be a target, got {targets:?} from {edges:#?}"
    );
}

fn g6_brace_fixture(mcp: &str) -> TempDir {
    let cargo = cargo_lib("g6_brace");
    write_fixture(&[
        ("Cargo.toml", cargo.as_str()),
        ("lib.rs", "pub mod aicx;\n"),
        (
            "aicx/mod.rs",
            "pub struct Intent;\npub mod shell;\npub mod mcp;\n",
        ),
        ("aicx/shell.rs", "pub fn parse() {}\n"),
        ("aicx/mcp.rs", mcp),
    ])
}

#[test]
fn g6_brace_nested_self_reaches_shell() {
    let fixture = g6_brace_fixture(
        "use super::{Intent, shell::{self}};\n\npub fn go() {\n    shell::parse();\n}\n",
    );
    let edges = snapshot_edges(fixture.path());
    assert_exact_edge_targets(&edges, "aicx/mcp.rs", &["aicx/shell.rs"]);
}

#[test]
fn g6_brace_nested_alias_reaches_shell() {
    let fixture = g6_brace_fixture(
        "use super::{shell::{self as sh}};\n\npub fn go() {\n    sh::parse();\n}\n",
    );
    let edges = snapshot_edges(fixture.path());
    assert_exact_edge_targets(&edges, "aicx/mcp.rs", &["aicx/shell.rs"]);
}

#[test]
fn g6_brace_impact_lists_brace_consumer() {
    let fixture = g6_brace_fixture(
        "use super::{Intent, shell::{self}};\n\npub fn go() {\n    shell::parse();\n}\n",
    );
    let consumers = impact_consumer_files(fixture.path(), "aicx/shell.rs");
    assert!(
        consumers.iter().any(|file| file == "aicx/mcp.rs"),
        "mcp.rs must be a direct consumer of aicx/shell.rs, got {consumers:?}"
    );
}

#[test]
fn g6_reexport_item_reaches_defining_file() {
    let cargo = cargo_lib("mycrate");
    let fixture = write_fixture(&[
        ("Cargo.toml", cargo.as_str()),
        ("lib.rs", "pub mod snapshot;\npub use snapshot::Snapshot;\n"),
        ("snapshot.rs", "pub struct Snapshot;\n"),
        (
            "tests/rt.rs",
            "use mycrate::Snapshot;\n\npub fn touch(value: Snapshot) {\n    let _ = value;\n}\n",
        ),
    ]);
    let edges = snapshot_edges(fixture.path());
    assert_definition_edge(&edges, "tests/rt.rs", "snapshot.rs", "lib.rs");
}

#[test]
fn g6_reexport_alias_reaches_defining_file() {
    let cargo = cargo_lib("mycrate");
    let fixture = write_fixture(&[
        ("Cargo.toml", cargo.as_str()),
        (
            "lib.rs",
            "pub mod engine;\npub use engine::Runner as Driver;\n",
        ),
        ("engine.rs", "pub struct Runner;\n"),
        (
            "tests/alias.rs",
            "use mycrate::Driver;\n\npub fn touch(value: Driver) {\n    let _ = value;\n}\n",
        ),
    ]);
    let edges = snapshot_edges(fixture.path());
    assert_definition_edge(&edges, "tests/alias.rs", "engine.rs", "lib.rs");
}

#[test]
fn g6_reexport_chain_reaches_defining_file() {
    let cargo = cargo_lib("g6_reexport_chain");
    let fixture = write_fixture(&[
        ("Cargo.toml", cargo.as_str()),
        ("lib.rs", "pub mod cli;\npub use cli::Command;\n"),
        (
            "cli/mod.rs",
            "pub mod command;\npub use command::{Command, Other};\n",
        ),
        (
            "cli/command/mod.rs",
            "pub struct Command;\npub struct Other;\n",
        ),
    ]);
    let edges = snapshot_edges(fixture.path());
    assert_exact_edge_targets(&edges, "lib.rs", &["cli/command/mod.rs", "cli/mod.rs"]);
}

#[test]
fn g6_reexport_workspace_reaches_defining_file() {
    let fixture = write_fixture(&[
        (
            "Cargo.toml",
            "[workspace]\nmembers = [\"app\", \"core\"]\nresolver = \"2\"\n",
        ),
        (
            "app/Cargo.toml",
            "[package]\nname = \"myapp\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nmycore = { path = \"../core\" }\n",
        ),
        (
            "app/src/lib.rs",
            "pub use mycore::{Recorder, RecorderConfig};\n",
        ),
        (
            "core/Cargo.toml",
            "[package]\nname = \"mycore\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        (
            "core/src/lib.rs",
            "pub mod audio;\npub use audio::recorder::{Recorder, RecorderConfig};\n",
        ),
        ("core/src/audio/mod.rs", "pub mod recorder;\n"),
        (
            "core/src/audio/recorder.rs",
            "pub struct Recorder;\npub struct RecorderConfig;\n",
        ),
    ]);
    let edges = snapshot_edges(fixture.path());
    assert_definition_edge(
        &edges,
        "app/src/lib.rs",
        "core/src/audio/recorder.rs",
        "core/src/lib.rs",
    );
}

#[test]
fn g6_reexport_impact_lists_reexport_consumer() {
    let cargo = cargo_lib("mycrate");
    let fixture = write_fixture(&[
        ("Cargo.toml", cargo.as_str()),
        ("lib.rs", "pub mod snapshot;\npub use snapshot::Snapshot;\n"),
        ("snapshot.rs", "pub struct Snapshot;\n"),
        (
            "tests/rt.rs",
            "use mycrate::Snapshot;\n\npub fn touch(value: Snapshot) {\n    let _ = value;\n}\n",
        ),
    ]);
    let consumers = impact_consumer_files(fixture.path(), "snapshot.rs");
    assert!(
        consumers.iter().any(|file| file == "tests/rt.rs"),
        "tests/rt.rs must be a direct consumer of snapshot.rs, got {consumers:?}"
    );
}

fn g6_parent_config_fixture() -> TempDir {
    let cargo = cargo_lib("g6_parent_config");
    write_fixture(&[
        ("Cargo.toml", cargo.as_str()),
        ("lib.rs", "pub mod config;\n"),
        (
            "config/mod.rs",
            "pub struct Config;\npub struct A;\npub struct B;\npub mod churn;\npub mod grouped;\n",
        ),
        ("config/churn.rs", "use super::Config;\n"),
        ("config/grouped.rs", "use super::{\n    A,\n    B,\n};\n"),
    ])
}

#[test]
fn g6_parent_super_item_reaches_parent() {
    let fixture = g6_parent_config_fixture();
    let edges = snapshot_edges(fixture.path());
    assert_exact_edge_targets(&edges, "config/churn.rs", &["config/mod.rs"]);
}

#[test]
fn g6_parent_super_brace_reaches_parent() {
    let fixture = g6_parent_config_fixture();
    let edges = snapshot_edges(fixture.path());
    assert_exact_edge_targets(&edges, "config/grouped.rs", &["config/mod.rs"]);
}

#[test]
fn g6_parent_impact_lists_parent_consumer() {
    let fixture = g6_parent_config_fixture();
    let consumers = impact_consumer_files(fixture.path(), "config/mod.rs");
    assert!(
        consumers.iter().any(|file| file == "config/churn.rs"),
        "churn.rs must be a direct consumer of config/mod.rs, got {consumers:?}"
    );
}

#[test]
fn g6_parent_super_super_reaches_ancestor() {
    let cargo = cargo_lib("g6_parent_ancestor");
    let fixture = write_fixture(&[
        ("Cargo.toml", cargo.as_str()),
        ("lib.rs", "pub mod a;\n"),
        ("a/mod.rs", "pub struct Config;\npub mod b;\n"),
        ("a/b/mod.rs", "pub mod c;\n"),
        ("a/b/c.rs", "use super::super::Config;\n"),
    ]);
    let edges = snapshot_edges(fixture.path());
    assert_exact_edge_targets(&edges, "a/b/c.rs", &["a/mod.rs"]);
}

#[test]
fn g6_parent_impl_reaches_parent() {
    let cargo = cargo_lib("g6_parent_impl");
    let fixture = write_fixture(&[
        ("Cargo.toml", cargo.as_str()),
        ("lib.rs", "pub mod parent;\n"),
        ("parent.rs", "pub struct Config;\npub mod child;\n"),
        ("parent/child.rs", "impl super::Config {}\n"),
    ]);
    let edges = snapshot_edges(fixture.path());
    assert_exact_edge_targets(&edges, "parent/child.rs", &["parent.rs"]);
}

#[test]
fn g6_parent_glob_reaches_file_parent() {
    let cargo = cargo_lib("g6_parent_foo_file");
    let fixture = write_fixture(&[
        ("Cargo.toml", cargo.as_str()),
        ("lib.rs", "pub mod foo;\n"),
        ("foo.rs", "pub mod bar;\n"),
        ("foo/bar.rs", "use super::*;\n"),
    ]);
    let edges = snapshot_edges(fixture.path());
    assert_exact_edge_targets(&edges, "foo/bar.rs", &["foo.rs"]);
}

#[test]
fn g6_parent_glob_reaches_mod_rs_parent() {
    let cargo = cargo_lib("g6_parent_foo_mod");
    let fixture = write_fixture(&[
        ("Cargo.toml", cargo.as_str()),
        ("lib.rs", "pub mod foo;\n"),
        ("foo/mod.rs", "pub mod bar;\n"),
        ("foo/bar.rs", "use super::*;\n"),
    ]);
    let edges = snapshot_edges(fixture.path());
    assert_exact_edge_targets(&edges, "foo/bar.rs", &["foo/mod.rs"]);
}

#[test]
fn g6_parent_glob_reaches_path_declarer() {
    let cargo = cargo_lib("g6_parent_path");
    let fixture = write_fixture(&[
        ("Cargo.toml", cargo.as_str()),
        ("lib.rs", "pub mod owner;\n"),
        (
            "owner.rs",
            "#[path = \"owned_child.rs\"]\nmod owned_child;\n",
        ),
        ("owned_child.rs", "use super::*;\n"),
    ]);
    let edges = snapshot_edges(fixture.path());
    assert_exact_edge_targets(&edges, "owned_child.rs", &["owner.rs"]);
}

#[test]
fn g6_parent_inline_cfg_test_adds_no_parent_edge() {
    let cargo = cargo_lib("g6_parent_inline");
    let fixture = write_fixture(&[
        ("Cargo.toml", cargo.as_str()),
        ("lib.rs", "pub mod nested;\n"),
        ("nested/mod.rs", "pub mod leaf;\n"),
        (
            "nested/leaf.rs",
            "pub fn live() {}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n}\n",
        ),
    ]);
    let edges = snapshot_edges(fixture.path());
    assert_exact_edge_targets(&edges, "nested/leaf.rs", &[] as &[&str]);
}
