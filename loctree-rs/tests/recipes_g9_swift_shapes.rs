//! G9 recipe tests — Swift shapes that drop `implicit_symbol` edges.
//!
//! Each fixture is a temporary directory of `.swift` files, copied from a
//! real Swift app. Positive tests require the using file's `implicit_symbol`
//! targets to equal the expected set, so a fix that floods edges fails too.
//! Negative tests require the named edge or symbol consumer to be absent.
//! Two `who-imports` tests run `loct query who-imports`, the CLI entry of
//! `query_who_imports`, and require that command to list the using file.
//!
//! Helpers `loct`, `snapshot_edges`, and `edge_str` are copied from
//! `tests/recipes_e5.rs`. They are private to that integration-test crate.
//!
//! 𝚅𝚒𝚋𝚎𝚌𝚛𝚊𝚏𝚝𝚎𝚍. with AI Agents by Vetcoders (c)2024-2026 LibraxisAI

use assert_cmd::Command;
use assert_cmd::cargo::cargo_bin_cmd;
use serde_json::Value;
use std::collections::BTreeSet;
use tempfile::TempDir;

/// Binary-wide fallback cache so no test command ever writes fixture
/// snapshots into the operator-global cache. Mirrors
/// `tests/e2e_cli.rs::test_cache_dir`.
fn test_cache_dir() -> &'static std::path::Path {
    static CACHE: std::sync::LazyLock<TempDir> =
        std::sync::LazyLock::new(|| TempDir::new().expect("shared test cache dir"));
    CACHE.path()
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

/// Run a bracketed jq filter (`[.edges[]]`, `[.files[]]`) and return the array.
///
/// Wrapped in `[...]` rather than a bare `.edges`: the existing e2e suite
/// (`tests/e2e_cli.rs`) only ever exercises this query engine through that
/// exact bracketed-streaming shape (`[.edges[] | select(...)] | length`) or
/// plain scalar/dotted paths (`.metadata.file_count`); a bare top-level
/// array field with no proven precedent is a needless risk when this
/// equivalent, already-proven shape is available.
fn snapshot_query(fixture: &std::path::Path, filter: &str) -> Vec<Value> {
    let cache = TempDir::new().expect("temp cache");
    let output = loct()
        .current_dir(fixture)
        .env("LOCT_CACHE_DIR", cache.path())
        .arg(filter)
        .assert()
        .success()
        .get_output()
        .clone();
    let value: Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|err| panic!("{filter} must be JSON: {err}"));
    value.as_array().cloned().unwrap_or_default()
}

fn snapshot_edges(fixture: &std::path::Path) -> Vec<Value> {
    snapshot_query(fixture, "[.edges[]]")
}

fn snapshot_files(fixture: &std::path::Path) -> Vec<Value> {
    snapshot_query(fixture, "[.files[]]")
}

fn edge_str<'a>(edge: &'a Value, key: &str) -> Option<&'a str> {
    edge.get(key).and_then(Value::as_str)
}

fn write_swift_fixture(files: &[(&str, &str)]) -> TempDir {
    let root = TempDir::new().expect("swift fixture");
    for (rel, source) in files {
        let path = root.path().join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("fixture directory");
        }
        std::fs::write(path, source).expect("fixture source");
    }
    root
}

fn implicit_targets<'a>(edges: &'a [Value], from: &str) -> BTreeSet<&'a str> {
    edges
        .iter()
        .filter(|edge| {
            edge_str(edge, "label") == Some("implicit_symbol")
                && edge_str(edge, "from") == Some(from)
        })
        .filter_map(|edge| edge_str(edge, "to"))
        .collect()
}

fn assert_implicit_targets(edges: &[Value], from: &str, expected: &[&str]) {
    let want: BTreeSet<&str> = expected.iter().copied().collect();
    assert_eq!(
        implicit_targets(edges, from),
        want,
        "{from} implicit_symbol targets must equal {expected:?}, got edges: {edges:#?}"
    );
}

/// `loct query who-imports` — the CLI path that calls `query_who_imports`.
fn who_imports_stdout(fixture: &std::path::Path, target: &str) -> String {
    let cache = TempDir::new().expect("temp cache");
    let output = loct()
        .current_dir(fixture)
        .env("LOCT_CACHE_DIR", cache.path())
        .args(["query", "who-imports", target])
        .assert()
        .success()
        .get_output()
        .clone();
    String::from_utf8(output.stdout).expect("who-imports stdout is utf-8")
}

fn slice_json(fixture: &std::path::Path, target: &str) -> Value {
    let cache = TempDir::new().expect("temp cache");
    let output = loct()
        .current_dir(fixture)
        .env("LOCT_CACHE_DIR", cache.path())
        .args(["slice", target, "--json"])
        .assert()
        .success()
        .get_output()
        .clone();
    serde_json::from_slice(&output.stdout).expect("slice JSON")
}

/// `actor VoiceLabRuntime` is a type the rest of the module constructs.
/// The declaration regex never records `actor`, so the constructing file
/// grows no `implicit_symbol` edge.
#[test]
fn g9_actor_is_a_consumer_target() {
    let fixture = write_swift_fixture(&[
        (
            "VoiceLabRuntime.swift",
            "actor VoiceLabRuntime { func start() {} }\n",
        ),
        (
            "App.swift",
            "final class AppModel { let runtime = VoiceLabRuntime() }\n",
        ),
    ]);
    let edges = snapshot_edges(fixture.path());
    assert_implicit_targets(&edges, "App.swift", &["VoiceLabRuntime.swift"]);
}

/// `protocol OnboardingEngine` is a consumer target the same way a class is.
/// `is_implicit_symbol_export` drops kind `protocol`, so the view model
/// that stores `any OnboardingEngine` grows no edge.
#[test]
fn g9_protocol_is_a_consumer_target() {
    let fixture = write_swift_fixture(&[
        (
            "OnboardingEngine.swift",
            "protocol OnboardingEngine { func next() }\n",
        ),
        (
            "OnboardingViewModel.swift",
            "final class OnboardingViewModel { let engine: any OnboardingEngine; init(engine: any OnboardingEngine) { self.engine = engine } }\n",
        ),
    ]);
    let edges = snapshot_edges(fixture.path());
    assert_implicit_targets(
        &edges,
        "OnboardingViewModel.swift",
        &["OnboardingEngine.swift"],
    );
}

/// `@Observable` and `@MainActor` sit on the declaration line. The export
/// regex accepts only `@objc` there, so both types are invisible and the
/// file that constructs them grows no edges.
#[test]
fn g9_attribute_on_declaration_line_is_exported() {
    let fixture = write_swift_fixture(&[
        (
            "HarnessModel.swift",
            "import Observation\n@Observable final class HarnessModel { var count = 0 }\n",
        ),
        (
            "Coordinator.swift",
            "@MainActor final class Coordinator {}\n",
        ),
        (
            "Harness.swift",
            "func boot() {\n    let model = HarnessModel()\n    let coordinator = Coordinator()\n}\n",
        ),
    ]);
    let edges = snapshot_edges(fixture.path());
    assert_implicit_targets(
        &edges,
        "Harness.swift",
        &["Coordinator.swift", "HarnessModel.swift"],
    );
}

/// An extension uses the extended type. `SettingsTab.swift` names
/// `SettingsSection` only as `extension SettingsSection`, and that name is
/// recorded as the file's own export, so the usage scan skips it.
#[test]
fn g9_extension_uses_the_extended_type() {
    let fixture = write_swift_fixture(&[
        (
            "SettingsViewModel.swift",
            "enum SettingsSection { case general }\n",
        ),
        (
            "SettingsTab.swift",
            "extension SettingsSection { var title: String { \"General\" } }\n",
        ),
    ]);
    let edges = snapshot_edges(fixture.path());
    assert_implicit_targets(&edges, "SettingsTab.swift", &["SettingsViewModel.swift"]);
}

/// Padding lines before `LateType`. Each line is
/// `_ = alphaN + betaN + gammaN`. `_` is not an identifier, and none of
/// those three names is declared in the file, so the usage scan stores
/// three entries per line. 667 × 3 = 2001 stored entries before `LateType`,
/// past the 1500-entry cap.
const LATE_TYPE_PADDING_LINES: usize = 667;

fn big_swift_source() -> String {
    let mut source = String::from("func fill() {\n");
    for n in 0..LATE_TYPE_PADDING_LINES {
        source.push_str(&format!("    _ = alpha{n} + beta{n} + gamma{n}\n"));
    }
    source.push_str("    _ = LateType()\n}\n");
    source
}

/// Stored usage entries the Swift scan would keep from the prefix before
/// `LateType`: identifier-shaped words, minus the keyword `func` and the
/// file's own declaration `fill`.
fn stored_usage_entries_before_late(source: &str) -> usize {
    let late_at = source.find("_ = LateType()").expect("late use");
    source[..late_at]
        .split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_')
        .filter(|word| {
            let Some(first) = word.chars().next() else {
                return false;
            };
            first.is_ascii_alphabetic() && !matches!(*word, "func" | "fill")
        })
        .count()
}

fn assert_late_type_past_stored_cap(source: &str) {
    let stored_before = stored_usage_entries_before_late(source);
    assert!(
        stored_before >= 2000,
        "padding must place LateType after at least 2000 stored usage entries, counted {stored_before}"
    );
}

fn assert_big_swift_stored_cap(fixture: &std::path::Path) {
    let files = snapshot_files(fixture);
    let usages = files
        .iter()
        .find(|file| edge_str(file, "path") == Some("Big.swift"))
        .and_then(|file| file.get("symbol_usages"))
        .and_then(Value::as_array)
        .expect("Big.swift symbol_usages in [.files[]]");
    assert!(
        usages.len() > 2000,
        "Big.swift must store all usages past the retired 1500 cap without truncation, got {}",
        usages.len()
    );
    assert!(
        usages
            .iter()
            .any(|u| u.get("name").and_then(Value::as_str) == Some("LateType")),
        "Big.swift symbol_usages must retain LateType past 1500 tokens"
    );
}

/// A type first named after the 1500-usage cap (`parse_symbol_usages`
/// returns before `(name, line)` dedup) gets no edge. This is the shape of
/// a 3507-line store file.
#[test]
fn g9_type_named_after_1500_tokens_gets_edge() {
    let source = big_swift_source();
    assert_late_type_past_stored_cap(&source);

    let fixture = write_swift_fixture(&[
        ("Late.swift", "struct LateType {}\n"),
        ("Big.swift", &source),
    ]);
    assert_big_swift_stored_cap(fixture.path());
    let edges = snapshot_edges(fixture.path());
    assert_implicit_targets(&edges, "Big.swift", &["Late.swift"]);
}

/// `extension Dictionary where Key == PromptFile` must not publish
/// `Dictionary` as a binding target. `Store.swift` uses only the stdlib
/// `Dictionary`, so it is neither an edge target nor a symbol consumer of
/// `PromptPanel.swift`.
#[test]
fn g9_extension_of_stdlib_type_creates_no_consumers() {
    let fixture = write_swift_fixture(&[
        (
            "PromptPanel.swift",
            "struct PromptFile: Hashable { let name: String }\nextension Dictionary where Key == PromptFile { var names: [String] { keys.map(\\.name) } }\n",
        ),
        (
            "Store.swift",
            "final class Store { var counts = Dictionary<String, Int>() }\n",
        ),
    ]);
    let edges = snapshot_edges(fixture.path());
    let store_to_panel = edges.iter().find(|edge| {
        edge_str(edge, "from") == Some("Store.swift")
            && edge_str(edge, "to") == Some("PromptPanel.swift")
    });
    assert!(
        store_to_panel.is_none(),
        "Store.swift must not gain an edge to PromptPanel.swift, got edges: {edges:#?}"
    );

    let slice = slice_json(fixture.path(), "PromptPanel.swift");
    let consumers = slice["symbolConsumers"]
        .as_array()
        .expect("symbolConsumers");
    let names_store = consumers.iter().any(|row| {
        row.get("path")
            .and_then(Value::as_str)
            .is_some_and(|path| path == "Store.swift" || path.ends_with("/Store.swift"))
    });
    assert!(
        !names_store,
        "symbolConsumers of PromptPanel.swift must not contain Store.swift, got slice: {slice:#?}"
    );
}

/// Two files exporting `protocol Engine` are ambiguous. The using file gets
/// no `implicit_symbol` edge to either file: exactly one same-language
/// exporter is required for protocols too.
#[test]
fn g9_ambiguous_protocol_gets_no_edge() {
    let fixture = write_swift_fixture(&[
        ("A/Engine.swift", "protocol Engine {}\n"),
        ("B/Engine.swift", "protocol Engine {}\n"),
        ("User.swift", "func run(_ e: any Engine) {}\n"),
    ]);
    let edges = snapshot_edges(fixture.path());
    assert_implicit_targets(&edges, "User.swift", &[]);
}

/// `who-imports` for `Late.swift` must list `Big.swift`.
///
/// Same fixture as `g9_type_named_after_1500_tokens_gets_edge`: `LateType`
/// is first named after the stored usage cap. The graph edge can exist
/// while `query_who_imports` still drops it, because file-mode confirmation
/// searches the stored `symbol_usages` list and not the uncapped name set.
#[test]
fn g9_who_imports_confirms_edge_past_1500_tokens() {
    let source = big_swift_source();
    assert_late_type_past_stored_cap(&source);
    let fixture = write_swift_fixture(&[
        ("Late.swift", "struct LateType {}\n"),
        ("Big.swift", &source),
    ]);
    assert_big_swift_stored_cap(fixture.path());
    let stdout = who_imports_stdout(fixture.path(), "Late.swift");
    assert!(
        stdout.contains("Big.swift"),
        "who-imports Late.swift must list Big.swift, got: {stdout}"
    );
}

/// `who-imports` for `SettingsViewModel.swift` must list `SettingsTab.swift`.
///
/// Same fixture as `g9_extension_uses_the_extended_type`. The extension
/// file is the consumer of `SettingsSection`.
#[test]
fn g9_who_imports_confirms_extension_use() {
    let fixture = write_swift_fixture(&[
        (
            "SettingsViewModel.swift",
            "enum SettingsSection { case general }\n",
        ),
        (
            "SettingsTab.swift",
            "extension SettingsSection { var title: String { \"General\" } }\n",
        ),
    ]);
    let stdout = who_imports_stdout(fixture.path(), "SettingsViewModel.swift");
    assert!(
        stdout.contains("SettingsTab.swift"),
        "who-imports SettingsViewModel.swift must list SettingsTab.swift, got: {stdout}"
    );
}

fn git(root: &std::path::Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .expect("git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A later command in one cache must keep an `implicit_symbol` edge when it
/// rescans after another file changes.
///
/// The fixture is the actor pair from `g9_actor_is_a_consumer_target`, plus
/// `Other.swift`. The temp dir is a git checkout because a non-git root
/// never reports dirty: the second command would serve the first snapshot
/// and would not rebuild edges. Appending to `Other.swift` trips
/// `[DRIFT]`, and the rescan reuses the cached analysis of the unchanged
/// Swift files. The `App.swift` → `VoiceLabRuntime.swift` edge has to
/// survive that reuse.
#[test]
fn g9_rescan_with_shared_cache_keeps_implicit_edges() {
    let fixture = write_swift_fixture(&[
        (
            "VoiceLabRuntime.swift",
            "actor VoiceLabRuntime { func start() {} }\n",
        ),
        (
            "App.swift",
            "final class AppModel { let runtime = VoiceLabRuntime() }\n",
        ),
        ("Other.swift", "struct Other {}\n"),
    ]);
    git(
        fixture.path(),
        &["-c", "init.defaultBranch=main", "init", "-q"],
    );
    git(fixture.path(), &["add", "-A"]);
    git(
        fixture.path(),
        &[
            "-c",
            "user.email=test@example.com",
            "-c",
            "user.name=Test User",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "-m",
            "fixture",
        ],
    );

    let cache = TempDir::new().expect("shared cache");
    loct()
        .current_dir(fixture.path())
        .env("LOCT_CACHE_DIR", cache.path())
        .env("LOCT_NO_GITIGNORE", "1")
        .args(["scan", "--quiet"])
        .assert()
        .success();

    let other = fixture.path().join("Other.swift");
    let mut text = std::fs::read_to_string(&other).expect("Other.swift");
    text.push_str("// rescan\n");
    std::fs::write(&other, text).expect("append to Other.swift");

    let output = loct()
        .current_dir(fixture.path())
        .env("LOCT_CACHE_DIR", cache.path())
        .env("LOCT_NO_GITIGNORE", "1")
        .arg("[.edges[]]")
        .assert()
        .success()
        .get_output()
        .clone();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("[DRIFT] Snapshot content changed, rescanning..."),
        "second command must rescan after Other.swift changes, stderr: {stderr}"
    );
    let edges: Value = serde_json::from_slice(&output.stdout).expect("[.edges[]] must be JSON");
    let edges = edges.as_array().cloned().unwrap_or_default();
    assert!(
        edges.iter().any(|edge| {
            edge_str(edge, "label") == Some("implicit_symbol")
                && edge_str(edge, "from") == Some("App.swift")
                && edge_str(edge, "to") == Some("VoiceLabRuntime.swift")
        }),
        "App.swift must keep an implicit_symbol edge to VoiceLabRuntime.swift after rescan, got edges: {edges:#?}"
    );
}
