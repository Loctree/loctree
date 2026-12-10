//! G7 module-shape fixtures. Each test asserts the exact edge targets of one
//! file in a temporary crate. Helpers are copied from `recipes_e5.rs` because
//! they are private to that integration-test crate.
//!
//! 𝚅𝚒𝚋𝚎𝚌𝚛𝚊𝚏𝚝𝚎𝚍. with AI Agents by Vetcoders (c)2024-2026 LibraxisAI

use assert_cmd::Command;
use assert_cmd::cargo::cargo_bin_cmd;
use serde_json::Value;
use tempfile::TempDir;

fn test_cache_dir() -> &'static std::path::Path {
    static CACHE: std::sync::LazyLock<TempDir> =
        std::sync::LazyLock::new(|| TempDir::new().expect("shared test cache dir"));
    CACHE.path()
}

fn loct() -> Command {
    let mut cmd = cargo_bin_cmd!("loct");
    cmd.env("LOCT_OPEN_BROWSER", "0");
    cmd.env("LOCT_CACHE_DIR", test_cache_dir());
    cmd.env(loctree::snapshot::LOCT_ALLOW_NON_GIT_ROOT_ENV, "1");
    cmd
}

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

/// `super::Item` inside `#[cfg(test)] mod tests` names `Item` in this file.
/// `parent/child.rs` has no edge to `parent.rs`.
#[test]
fn g7_inline_super_item_stays_in_file() {
    let cargo = cargo_lib("g7_inline_super_item");
    let fixture = write_fixture(&[
        ("Cargo.toml", cargo.as_str()),
        ("lib.rs", "pub mod parent;\n"),
        ("parent.rs", "pub mod child;\npub struct Config;\n"),
        (
            "parent/child.rs",
            "pub struct Item;\n\n#[cfg(test)]\nmod tests {\n    use super::Item;\n}\n",
        ),
    ]);
    let edges = snapshot_edges(fixture.path());
    assert_exact_edge_targets(&edges, "parent/child.rs", &[] as &[&str]);
}

/// One inline module consumes one `super`. The second `super` is the file's parent.
#[test]
fn g7_inline_super_super_reaches_file_parent() {
    let cargo = cargo_lib("g7_inline_super_super");
    let fixture = write_fixture(&[
        ("Cargo.toml", cargo.as_str()),
        ("lib.rs", "pub mod a;\n"),
        ("a/mod.rs", "pub struct Config;\npub mod b;\n"),
        (
            "a/b.rs",
            "#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() {\n        use super::super::Config;\n    }\n}\n",
        ),
    ]);
    let edges = snapshot_edges(fixture.path());
    assert_exact_edge_targets(&edges, "a/b.rs", &["a/mod.rs"]);
}

/// A doc comment before `#[cfg(test)]` still belongs to that test module.
/// `use super::*` inside it does not edge the parent.
#[test]
fn g7_doc_comment_before_cfg_test_adds_no_parent_edge() {
    let cargo = cargo_lib("g7_doc_cfg_test");
    let fixture = write_fixture(&[
        ("Cargo.toml", cargo.as_str()),
        ("lib.rs", "pub mod parent;\n"),
        ("parent.rs", "pub mod child;\npub struct Config;\n"),
        (
            "parent/child.rs",
            "/// tests\n#[cfg(test)]\nmod tests {\n    use super::*;\n}\n",
        ),
    ]);
    let edges = snapshot_edges(fixture.path());
    assert_exact_edge_targets(&edges, "parent/child.rs", &[] as &[&str]);
}

/// `use super::*` in a crate-root child's test module stays in that file.
/// The file-level `use crate::cursor::State` is the only edge.
#[test]
fn g7_crate_root_child_test_glob_adds_no_crate_root_edge() {
    let cargo = cargo_lib("g7_crate_root_child");
    let fixture = write_fixture(&[
        ("Cargo.toml", cargo.as_str()),
        ("lib.rs", "pub mod diff;\npub mod cursor;\n"),
        ("cursor.rs", "pub struct State;\n"),
        (
            "diff.rs",
            "use crate::cursor::State;\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n}\n",
        ),
    ]);
    let edges = snapshot_edges(fixture.path());
    assert_exact_edge_targets(&edges, "diff.rs", &["cursor.rs"]);
}

/// A file-level `use crate::cursor::{State, Error}` names `cursor.rs`.
/// The brace form does not add an edge to the crate root.
#[test]
fn g7_brace_crate_use_adds_no_crate_root_edge() {
    let cargo = cargo_lib("g7_brace_crate_use");
    let fixture = write_fixture(&[
        ("Cargo.toml", cargo.as_str()),
        ("lib.rs", "pub mod diff;\npub mod cursor;\n"),
        ("cursor.rs", "pub struct State;\npub struct Error;\n"),
        (
            "diff.rs",
            "use crate::cursor::{State, Error};\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n}\n",
        ),
    ]);
    let edges = snapshot_edges(fixture.path());
    assert_exact_edge_targets(&edges, "diff.rs", &["cursor.rs"]);
}

/// A `#[cfg(test)]` external module keeps its own `#[path]`, and the next
/// declaration keeps the path written on it.
#[test]
fn g7_cfg_test_path_module_keeps_its_mod_edge() {
    let cargo = cargo_lib("g7_cfg_test_path");
    let fixture = write_fixture(&[
        ("Cargo.toml", cargo.as_str()),
        ("lib.rs", "pub mod ledger;\n"),
        (
            "ledger.rs",
            "#[cfg(test)]\n#[path = \"ledger/forward_tests.rs\"]\nmod forward_tests;\n#[path = \"ledger/adjudication.rs\"]\npub mod adjudication;\n",
        ),
        ("ledger/forward_tests.rs", "pub fn exercise() {}\n"),
        ("ledger/adjudication.rs", "pub struct Verdict;\n"),
    ]);
    let edges = snapshot_edges(fixture.path());
    assert_exact_edge_targets(
        &edges,
        "ledger.rs",
        &["ledger/adjudication.rs", "ledger/forward_tests.rs"],
    );
}

/// The consumer of the declaration after a `#[cfg(test)]` path module reaches
/// that declaration's file, not the test module's path.
#[test]
fn g7_cfg_test_path_does_not_lend_to_next_declaration() {
    let cargo = cargo_lib("g7_cfg_test_path_consumer");
    let fixture = write_fixture(&[
        ("Cargo.toml", cargo.as_str()),
        ("lib.rs", "pub mod ledger;\npub mod caller;\n"),
        (
            "ledger.rs",
            "#[cfg(test)]\n#[path = \"ledger/forward_tests.rs\"]\nmod forward_tests;\n#[path = \"ledger/adjudication.rs\"]\npub mod adjudication;\n",
        ),
        ("ledger/forward_tests.rs", "pub fn exercise() {}\n"),
        ("ledger/adjudication.rs", "pub struct Verdict;\n"),
        (
            "caller.rs",
            "use crate::ledger::adjudication::Verdict;\n\npub fn touch(value: Verdict) {\n    let _ = value;\n}\n",
        ),
    ]);
    let edges = snapshot_edges(fixture.path());
    assert_exact_edge_targets(&edges, "caller.rs", &["ledger/adjudication.rs"]);
}

/// A `#[cfg(test)]` module declared from the crate root keeps its `mod` edge.
#[test]
fn g7_cfg_test_crate_root_module_keeps_mod_edge() {
    let cargo = cargo_lib("g7_cfg_test_root");
    let fixture = write_fixture(&[
        ("Cargo.toml", cargo.as_str()),
        (
            "lib.rs",
            "#[cfg(test)]\n#[path = \"test_env.rs\"]\nmod test_env;\n",
        ),
        ("test_env.rs", "pub fn set() {}\n"),
    ]);
    let edges = snapshot_edges(fixture.path());
    assert_exact_edge_targets(&edges, "lib.rs", &["test_env.rs"]);
}

/// An attribute before `#[path]` does not hide the path. The consumer reaches
/// the file the path names.
#[test]
fn g7_attribute_before_path_reaches_declared_file() {
    let cargo = cargo_lib("g7_attr_before_path");
    let fixture = write_fixture(&[
        ("Cargo.toml", cargo.as_str()),
        ("lib.rs", "pub mod state;\npub mod caller;\n"),
        ("state/mod.rs", "pub mod history;\n"),
        (
            "state/history.rs",
            "#[cfg(unix)]\n#[path = \"audio_retention.rs\"]\npub mod audio_retention;\n",
        ),
        ("state/audio_retention.rs", "pub struct Lease;\n"),
        (
            "caller.rs",
            "use crate::state::history::audio_retention::Lease;\n\npub fn touch(lease: Lease) {\n    let _ = lease;\n}\n",
        ),
    ]);
    let edges = snapshot_edges(fixture.path());
    assert_exact_edge_targets(&edges, "caller.rs", &["state/audio_retention.rs"]);
}

/// File-level `use super::*` reaches the declaring parent. `verdict` is not
/// declared in this file; the inline module reaches it through that glob, so
/// the parent's `#[path]` target is an edge too.
#[test]
fn g7_inline_super_through_file_glob_reaches_parent_module() {
    let cargo = cargo_lib("g7_inline_super_glob");
    let fixture = write_fixture(&[
        ("Cargo.toml", cargo.as_str()),
        ("lib.rs", "pub mod ledger;\n"),
        (
            "ledger.rs",
            "#[path = \"ledger/verdict.rs\"]\npub mod verdict;\n#[path = \"ledger/ops.rs\"]\nmod ops;\n",
        ),
        ("ledger/verdict.rs", "pub struct Verdict;\n"),
        (
            "ledger/ops.rs",
            "use super::*;\n\n#[cfg(test)]\nmod tests {\n    use super::verdict::Verdict;\n}\n",
        ),
    ]);
    let edges = snapshot_edges(fixture.path());
    assert_exact_edge_targets(&edges, "ledger/ops.rs", &["ledger.rs", "ledger/verdict.rs"]);
}

/// A call inside `#[cfg(test)] mod` is not a call edge.
/// `provider.rs` names `test_env` only at that call, and has no edge to it.
#[test]
fn g7_calls_from_cfg_test_module_give_no_call_edge() {
    let cargo = cargo_lib("g7_cfg_test_call");
    let fixture = write_fixture(&[
        ("Cargo.toml", cargo.as_str()),
        (
            "lib.rs",
            "#[cfg(test)]\n#[path = \"test_env.rs\"]\nmod test_env;\npub mod provider;\n",
        ),
        ("test_env.rs", "pub fn data_dir_env_serial() {}\n"),
        (
            "provider.rs",
            "#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() {\n        let _env_serial = crate::test_env::data_dir_env_serial();\n    }\n}\n",
        ),
    ]);
    let edges = snapshot_edges(fixture.path());
    assert_exact_edge_targets(&edges, "provider.rs", &[] as &[&str]);
}

/// `/// Tests.` between `#[cfg(test)]` and `mod` still belongs to that module.
/// The call inside it does not edge `test_env.rs`.
#[test]
fn g7_doc_comment_before_cfg_test_does_not_leak_calls() {
    let cargo = cargo_lib("g7_doc_cfg_test_call");
    let fixture = write_fixture(&[
        ("Cargo.toml", cargo.as_str()),
        (
            "lib.rs",
            "#[cfg(test)]\n#[path = \"test_env.rs\"]\nmod test_env;\npub mod provider;\n",
        ),
        ("test_env.rs", "pub fn data_dir_env_serial() {}\n"),
        (
            "provider.rs",
            "#[cfg(test)]\n/// Tests.\nmod tests {\n    #[test]\n    fn t() {\n        let _env_serial = crate::test_env::data_dir_env_serial();\n    }\n}\n",
        ),
    ]);
    let edges = snapshot_edges(fixture.path());
    assert_exact_edge_targets(&edges, "provider.rs", &[] as &[&str]);
}
