//! Occurrence enrichment contracts: which range encloses a hit, and which
//! scope bucket a hit lands in.
//!
//! Contract A: a Swift computed property (`var body: some View { ... }`) owns
//! its brace body, so a call inside it is enclosed by the property, not by the
//! containing struct and not by a `let` binding nested in the body. A stored
//! property (`var count: Int = 0`) has no body and encloses nothing.
//!
//! Contract B: a Rust file that its parent declares only as
//! `#[cfg(test)] mod name;` is test code. The snapshot already promotes such a
//! file to `is_test`; every occurrence in it must read `scope_classification
//! == "test"`, and the `scope_classifications` rollup must agree with the
//! per-occurrence values.
//!
//! 𝚅𝚒𝚋𝚎𝚌𝚛𝚊𝚏𝚝𝚎𝚍. with AI Agents by Vetcoders (c)2024-2026 LibraxisAI

use assert_cmd::cargo::cargo_bin_cmd;
use serde_json::Value;
use tempfile::TempDir;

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

    fn occurrences_json(&self, identifier: &str) -> Value {
        let output = cargo_bin_cmd!("loct")
            .current_dir(self.root.path())
            .env("LOCT_CACHE_DIR", self.cache.path())
            .env("LOCT_OPEN_BROWSER", "0")
            .env(loctree::snapshot::LOCT_ALLOW_NON_GIT_ROOT_ENV, "1")
            .args(["occurrences", identifier, "--json"])
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        serde_json::from_slice(&output).expect("occurrences --json must be valid JSON")
    }
}

fn occurrences(json: &Value) -> &Vec<Value> {
    json["occurrences"]
        .as_array()
        .expect("response carries an `occurrences` array")
}

/// The single occurrence whose source line contains `needle`.
fn hit_on_line<'a>(occ: &'a [Value], file: &str, needle: &str) -> &'a Value {
    let matching: Vec<&Value> = occ
        .iter()
        .filter(|o| o["file"] == file && o["context"].as_str().unwrap_or("").contains(needle))
        .collect();
    assert_eq!(
        matching.len(),
        1,
        "expected exactly one hit in {file} on a line containing {needle:?}, got {matching:#?}"
    );
    matching[0]
}

fn enclosing_name(hit: &Value) -> &str {
    hit["enclosing_symbol"]["name"].as_str().unwrap_or("<none>")
}

// ---------------------------------------------------------------------------
// Contract A — Swift computed property is an enclosing range
// ---------------------------------------------------------------------------

const SWIFT_RAIL: &str = r#"import SwiftUI
struct Rail: View {
  let palette: Int
  var count: Int = 0
  var body: some View {
    GeometryReader { geometry in
      let spacingScale = 1
      VStack(spacing: CGFloat(spacingScale)) {
        mountedControl(1)
      }
    }
  }
  func bump() {
    mountedControl(2)
  }
  private func mountedControl(_ slot: Int) -> some View {
    EmptyView()
  }
}
"#;

const SWIFT_FILE: &str = "Sources/Rail/Rail.swift";

fn swift_rail_occurrences() -> Value {
    Project::new(&[(SWIFT_FILE, SWIFT_RAIL)]).occurrences_json("mountedControl")
}

#[test]
fn swift_call_inside_computed_body_is_enclosed_by_the_property() {
    let json = swift_rail_occurrences();
    let occ = occurrences(&json);
    assert_eq!(json["total"], 3, "two calls and one definition: {occ:#?}");

    let hit = hit_on_line(occ, SWIFT_FILE, "mountedControl(1)");
    assert_eq!(hit["line"], 9, "fixture line of the call inside `body`");
    assert_eq!(
        enclosing_name(hit),
        "body",
        "a call inside `var body: some View {{ .. }}` is enclosed by the computed \
         property `body`, not by the struct `Rail` nor the nested `let spacingScale`; \
         got enclosing_symbol = {}",
        hit["enclosing_symbol"]
    );
}

#[test]
fn swift_stored_property_does_not_enclose_the_next_method() {
    let json = swift_rail_occurrences();
    let occ = occurrences(&json);

    let hit = hit_on_line(occ, SWIFT_FILE, "mountedControl(2)");
    assert_eq!(hit["line"], 14, "fixture line of the call inside `bump`");
    assert_eq!(
        enclosing_name(hit),
        "bump",
        "a stored property `var count: Int = 0` has no body and must not stretch over \
         `func bump()`; got enclosing_symbol = {}",
        hit["enclosing_symbol"]
    );
}

#[test]
fn swift_definition_is_enclosed_by_itself() {
    let json = swift_rail_occurrences();
    let occ = occurrences(&json);

    let hit = hit_on_line(occ, SWIFT_FILE, "private func mountedControl");
    assert_eq!(hit["line"], 16, "fixture line of the definition");
    assert_eq!(
        enclosing_name(hit),
        "mountedControl",
        "the definition line is enclosed by the function it declares; got \
         enclosing_symbol = {}",
        hit["enclosing_symbol"]
    );
}

// ---------------------------------------------------------------------------
// Contract B — `#[cfg(test)] mod name;` file is test-scoped
// ---------------------------------------------------------------------------

const CARGO_TOML: &str = r#"[package]
name = "paste_fixture"
version = "0.1.0"
edition = "2024"

[lib]
path = "src/lib.rs"
"#;

const LIB_RS: &str = "pub struct PasteResult;\n\n#[cfg(test)]\nmod acceptance;\nmod shared;\n";

const ACCEPTANCE_RS: &str = "use super::*;\n\nfn t() {\n    let _ = PasteResult;\n}\n";

const SHARED_RS: &str =
    "use crate::PasteResult;\n\npub fn s() -> PasteResult {\n    PasteResult\n}\n";

fn paste_result_occurrences() -> Value {
    Project::new(&[
        ("Cargo.toml", CARGO_TOML),
        ("src/lib.rs", LIB_RS),
        ("src/acceptance.rs", ACCEPTANCE_RS),
        ("src/shared.rs", SHARED_RS),
    ])
    .occurrences_json("PasteResult")
}

fn scopes_in<'a>(occ: &'a [Value], file: &str) -> Vec<&'a str> {
    occ.iter()
        .filter(|o| o["file"] == file)
        .map(|o| o["scope_classification"].as_str().unwrap_or("<none>"))
        .collect()
}

fn rollup_count(json: &Value, scope: &str) -> u64 {
    json["scope_classifications"]
        .as_array()
        .expect("response carries a `scope_classifications` rollup")
        .iter()
        .filter(|entry| entry["scope_classification"] == scope)
        .map(|entry| entry["count"].as_u64().unwrap_or(0))
        .sum()
}

#[test]
fn rust_cfg_test_mod_file_hits_are_test_scoped() {
    let json = paste_result_occurrences();
    let occ = occurrences(&json);

    let acceptance = scopes_in(occ, "src/acceptance.rs");
    assert_eq!(
        acceptance.len(),
        1,
        "fixture has one `PasteResult` hit in src/acceptance.rs: {occ:#?}"
    );
    assert!(
        acceptance.iter().all(|scope| *scope == "test"),
        "src/acceptance.rs is declared only as `#[cfg(test)] mod acceptance;` in \
         src/lib.rs, so its hits are test-scoped; got {acceptance:?}"
    );
}

#[test]
fn rust_cfg_test_mod_parent_and_sibling_stay_production() {
    let json = paste_result_occurrences();
    let occ = occurrences(&json);

    let lib = scopes_in(occ, "src/lib.rs");
    let shared = scopes_in(occ, "src/shared.rs");
    assert_eq!(lib.len(), 1, "one hit in src/lib.rs: {occ:#?}");
    assert_eq!(shared.len(), 3, "three hits in src/shared.rs: {occ:#?}");
    assert!(
        lib.iter().all(|scope| *scope == "production"),
        "the parent declaring `#[cfg(test)] mod acceptance;` is production; got {lib:?}"
    );
    assert!(
        shared.iter().all(|scope| *scope == "production"),
        "a plain `mod shared;` sibling is production; got {shared:?}"
    );
}

#[test]
fn rust_scope_rollup_matches_per_occurrence_classification() {
    let json = paste_result_occurrences();
    let occ = occurrences(&json);
    assert_eq!(
        json["total"], 5,
        "1 lib + 1 acceptance + 3 shared: {occ:#?}"
    );

    let acceptance_hits = occ
        .iter()
        .filter(|o| o["file"] == "src/acceptance.rs")
        .count() as u64;
    for scope in ["production", "test"] {
        let per_occurrence = occ
            .iter()
            .filter(|o| o["scope_classification"] == scope)
            .count() as u64;
        assert_eq!(
            rollup_count(&json, scope),
            per_occurrence,
            "`scope_classifications` rollup for {scope:?} must equal the per-occurrence \
             count; rollup = {}",
            json["scope_classifications"]
        );
    }
    assert_eq!(
        rollup_count(&json, "test"),
        acceptance_hits,
        "rollup `test` count must equal the number of hits in src/acceptance.rs; rollup = {}",
        json["scope_classifications"]
    );
}

#[test]
fn rust_inline_cfg_test_hit_keeps_production_file_scope_in_file_context_and_by_file() {
    let inline_lib = r#"pub fn run_server() -> usize {
    42
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_only_probe() {
        let probe_only_token = run_server();
        assert_eq!(probe_only_token, 42);
    }
}
"#;
    let project = Project::new(&[("Cargo.toml", CARGO_TOML), ("src/lib.rs", inline_lib)]);
    let output = cargo_bin_cmd!("loct")
        .current_dir(project.root.path())
        .env("LOCT_CACHE_DIR", project.cache.path())
        .env("LOCT_OPEN_BROWSER", "0")
        .env(loctree::snapshot::LOCT_ALLOW_NON_GIT_ROOT_ENV, "1")
        .args([
            "occurrences",
            "probe_only_token",
            "--group-by-file",
            "--json",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let json: Value = serde_json::from_slice(&output).unwrap();
    let occ = occurrences(&json);
    assert_eq!(occ.len(), 2);
    assert!(
        occ.iter().all(|o| o["scope_classification"] == "test"),
        "individual occurrences inside inline #[cfg(test)] stay test-scoped: {occ:#?}"
    );
    let fc = json["file_context"]
        .as_array()
        .expect("file_context present");
    assert_eq!(fc.len(), 1);
    assert_eq!(fc[0]["file"], "src/lib.rs");
    assert_eq!(
        fc[0]["scope_classification"], "production",
        "inline #[cfg(test)] hits must not poison src/lib.rs file_context scope: {fc:#?}"
    );
    let by_file = json["by_file"].as_array().expect("by_file present");
    assert_eq!(by_file.len(), 1);
    assert_eq!(by_file[0]["file"], "src/lib.rs");
    assert_eq!(
        by_file[0]["scope_classification"], "production",
        "inline #[cfg(test)] hits must not poison src/lib.rs by_file scope: {by_file:#?}"
    );
}
