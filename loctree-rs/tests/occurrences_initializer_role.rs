//! Initializer reads are references. The binding name stays a definition.
//!
//! `loct occurrences <SYMBOL> --json` was reporting `match_role: "definition"`
//! for the right-hand identifier of `const AFTER_F1: fn() = target_symbol`.
//! That token is a read of `target_symbol`. The enclosing const is already
//! correct and must stay put.
//!
//! Contract:
//! - Rust: an identifier on the right of `=` in `const` / `static` / `let`
//!   (one line, or continued onto the next line) is `reference`.
//! - TypeScript and JavaScript: `export const handler = targetSymbol` and
//!   `const x = targetSymbol` — `targetSymbol` is `reference`. A value whose
//!   previous word is the introducer `fn` (`{ fn: targetSymbol }`) is
//!   `reference` too, including when that value sits on the following line.
//! - Guards, pinned to the role measured on `42fe00b4` (not to the wish):
//!   `fn target_symbol() {}` and `const target_symbol: u8 = 1` are
//!   `definition`, enclosed by the file. `pub use` is `import`, enclosed by
//!   the file. A call is `reference`. Private `const` / `static` names are
//!   `local_binding`. `let` names are `local_binding`. Exported `handler` is
//!   `definition` with kind `var`. Private `const x` is `mutation` (the `=`
//!   suffix is read as an assignment) with kind `variable`.
//!   `enclosing_symbol` is the value measured below on every hit.
//!
//! Mutants this file kills (the assertion is `match_role` unless noted):
//! - every token on an `=` line becomes `reference`, including the left-hand
//!   name — `rust_const_name_stays_local_binding`,
//!   `rust_static_name_stays_local_binding`,
//!   `rust_let_name_stays_local_binding`,
//!   `ts_handler_name_stays_definition`, `js_binding_name_stays_definition`,
//!   `ts_x_name_stays_mutation`, `js_x_name_stays_mutation`
//! - the patch covers Rust only — `ts_fn_key_value_is_reference`,
//!   `js_fn_key_value_is_reference`
//! - the patch covers only a line that itself starts with `const` /
//!   `static` / `let` — `rust_split_const_rhs_is_reference`,
//!   `rust_split_static_rhs_is_reference`, `rust_split_let_rhs_is_reference`
//! - the patch covers only `const`, not `static` or `let` —
//!   `rust_static_fn_pointer_initializer_is_reference`,
//!   `rust_let_fn_pointer_initializer_is_reference`
//!
//! On base `42fe00b4` the right-hand tests whose previous word is `fn` fail
//! because `match_role` is `definition`. A value that is alone on the line
//! after `=` is already `reference`. Plain `= targetSymbol` reads are
//! already `reference`.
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

fn unique_line(src: &str, needle: &str) -> u64 {
    let lines: Vec<(usize, &str)> = src
        .lines()
        .enumerate()
        .filter(|(_, line)| line.contains(needle))
        .collect();
    assert_eq!(
        lines.len(),
        1,
        "needle {needle:?} must mark exactly one fixture line, got {lines:?}"
    );
    (lines[0].0 as u64) + 1
}

fn hit_at_line<'a>(occ: &'a [Value], file: &str, line: u64) -> &'a Value {
    let matching: Vec<&Value> = occ
        .iter()
        .filter(|hit| hit["file"] == file && hit["line"] == line)
        .collect();
    assert_eq!(
        matching.len(),
        1,
        "expected exactly one hit in {file}:{line}, got {matching:#?}"
    );
    matching[0]
}

fn enclosing_name(hit: &Value) -> &str {
    hit["enclosing_symbol"]["name"].as_str().unwrap_or("<none>")
}

fn assert_role(hit: &Value, role: &str, name: &str, kind: &str) {
    assert_eq!(
        hit["match_role"].as_str(),
        Some(role),
        "match_role; full hit {hit:#?}"
    );
    assert_eq!(
        enclosing_name(hit),
        name,
        "enclosing_symbol.name; full hit {hit:#?}"
    );
    assert_eq!(
        hit["enclosing_symbol"]["kind"].as_str(),
        Some(kind),
        "enclosing_symbol.kind; full hit {hit:#?}"
    );
}

// ---------------------------------------------------------------------------
// Rust
// ---------------------------------------------------------------------------

const RUST_FILE: &str = "src/lib.rs";

const RUST_LIB: &str = r#"fn target_symbol() {}
const target_symbol: u8 = 1;
pub use crate::target_symbol;
fn caller() {
    target_symbol();
}
const AFTER_F1: fn() = target_symbol;
static AFTER_STATIC: fn() = target_symbol;
fn lets() {
    let after_let: fn() = target_symbol;
}
const AFTER_MULTI: fn() =
    target_symbol; // value-on-next-line const
const AFTER_SPLIT:
    fn() = target_symbol; // split const
static AFTER_STATIC_SPLIT:
    fn() = target_symbol; // split static
static AFTER_STATIC_MULTI: fn() =
    target_symbol; // value-on-next-line static
fn lets_split() {
    let after_let_split:
        fn() = target_symbol; // split let
}
fn lets_multi() {
    let after_let_multi: fn() =
        target_symbol; // value-on-next-line let
}
"#;

fn rust_occurrences(identifier: &str) -> Value {
    Project::new(&[(RUST_FILE, RUST_LIB)]).occurrences_json(identifier)
}

fn rust_target_hits() -> Value {
    rust_occurrences("target_symbol")
}

#[test]
fn rust_target_symbol_hit_count() {
    let json = rust_target_hits();
    let occ = occurrences(&json);
    assert_eq!(
        json["total"], 13,
        "two definitions, one import, one call, nine initializer reads: {occ:#?}"
    );
    assert_eq!(occ.len(), 13, "occurrences array length matches total");
}

#[test]
fn rust_fn_item_stays_definition() {
    let json = rust_target_hits();
    let line = unique_line(RUST_LIB, "fn target_symbol() {}");
    let hit = hit_at_line(occurrences(&json), RUST_FILE, line);
    // Measured on 42fe00b4: the one-line item is `definition`, enclosed by the file.
    assert_role(hit, "definition", RUST_FILE, "file");
}

#[test]
fn rust_const_item_stays_definition() {
    let json = rust_target_hits();
    let line = unique_line(RUST_LIB, "const target_symbol: u8 = 1;");
    let hit = hit_at_line(occurrences(&json), RUST_FILE, line);
    // Measured on 42fe00b4: `definition`, enclosed by the file.
    assert_role(hit, "definition", RUST_FILE, "file");
}

#[test]
fn rust_pub_use_stays_import() {
    let json = rust_target_hits();
    let line = unique_line(RUST_LIB, "pub use crate::target_symbol;");
    let hit = hit_at_line(occurrences(&json), RUST_FILE, line);
    // Measured on 42fe00b4: a `use` path is `import`, enclosed by the file.
    assert_role(hit, "import", RUST_FILE, "file");
}

#[test]
fn rust_call_in_function_body_stays_reference() {
    let json = rust_target_hits();
    let line = unique_line(RUST_LIB, "target_symbol();");
    let hit = hit_at_line(occurrences(&json), RUST_FILE, line);
    // Measured on 42fe00b4: a call is `reference`, enclosed by `caller`.
    assert_role(hit, "reference", "caller", "function");
}

#[test]
fn rust_const_fn_pointer_initializer_is_reference() {
    let json = rust_target_hits();
    let line = unique_line(RUST_LIB, "const AFTER_F1: fn() = target_symbol;");
    let hit = hit_at_line(occurrences(&json), RUST_FILE, line);
    assert_role(hit, "reference", "AFTER_F1", "const");
}

#[test]
fn rust_static_fn_pointer_initializer_is_reference() {
    let json = rust_target_hits();
    let line = unique_line(RUST_LIB, "static AFTER_STATIC: fn() = target_symbol;");
    let hit = hit_at_line(occurrences(&json), RUST_FILE, line);
    assert_role(hit, "reference", "AFTER_STATIC", "static");
}

#[test]
fn rust_let_fn_pointer_initializer_is_reference() {
    let json = rust_target_hits();
    let line = unique_line(RUST_LIB, "let after_let: fn() = target_symbol;");
    let hit = hit_at_line(occurrences(&json), RUST_FILE, line);
    assert_role(hit, "reference", "lets", "function");
}

#[test]
fn rust_multiline_const_rhs_is_reference() {
    let json = rust_target_hits();
    let line = unique_line(RUST_LIB, "value-on-next-line const");
    let hit = hit_at_line(occurrences(&json), RUST_FILE, line);
    // Measured on 42fe00b4: already `reference`, and the const does not own the next line.
    assert_role(hit, "reference", RUST_FILE, "file");
}

#[test]
fn rust_multiline_static_rhs_is_reference() {
    let json = rust_target_hits();
    let line = unique_line(RUST_LIB, "value-on-next-line static");
    let hit = hit_at_line(occurrences(&json), RUST_FILE, line);
    assert_role(hit, "reference", RUST_FILE, "file");
}

#[test]
fn rust_multiline_let_rhs_is_reference() {
    let json = rust_target_hits();
    let line = unique_line(RUST_LIB, "value-on-next-line let");
    let hit = hit_at_line(occurrences(&json), RUST_FILE, line);
    assert_role(hit, "reference", "lets_multi", "function");
}

#[test]
fn rust_split_const_rhs_is_reference() {
    let json = rust_target_hits();
    let line = unique_line(RUST_LIB, "split const");
    let hit = hit_at_line(occurrences(&json), RUST_FILE, line);
    // The declaration line does not own the continuation, so the file encloses this read.
    assert_role(hit, "reference", RUST_FILE, "file");
}

#[test]
fn rust_split_static_rhs_is_reference() {
    let json = rust_target_hits();
    let line = unique_line(RUST_LIB, "split static");
    let hit = hit_at_line(occurrences(&json), RUST_FILE, line);
    assert_role(hit, "reference", RUST_FILE, "file");
}

#[test]
fn rust_split_let_rhs_is_reference() {
    let json = rust_target_hits();
    let line = unique_line(RUST_LIB, "split let");
    let hit = hit_at_line(occurrences(&json), RUST_FILE, line);
    assert_role(hit, "reference", "lets_split", "function");
}

#[test]
fn rust_const_name_stays_local_binding() {
    let json = rust_occurrences("AFTER_F1");
    let occ = occurrences(&json);
    assert_eq!(json["total"], 1, "only the const name: {occ:#?}");
    let line = unique_line(RUST_LIB, "const AFTER_F1: fn() = target_symbol;");
    let hit = hit_at_line(occ, RUST_FILE, line);
    // Measured on 42fe00b4: a private const name is `local_binding`.
    assert_role(hit, "local_binding", "AFTER_F1", "const");
}

#[test]
fn rust_static_name_stays_local_binding() {
    let json = rust_occurrences("AFTER_STATIC");
    let occ = occurrences(&json);
    assert_eq!(json["total"], 1, "only the static name: {occ:#?}");
    let line = unique_line(RUST_LIB, "static AFTER_STATIC: fn() = target_symbol;");
    let hit = hit_at_line(occ, RUST_FILE, line);
    // Measured on 42fe00b4: a private static name is `local_binding`.
    assert_role(hit, "local_binding", "AFTER_STATIC", "static");
}

#[test]
fn rust_let_name_stays_local_binding() {
    let json = rust_occurrences("after_let");
    let occ = occurrences(&json);
    assert_eq!(json["total"], 1, "only the let name: {occ:#?}");
    let line = unique_line(RUST_LIB, "let after_let: fn() = target_symbol;");
    let hit = hit_at_line(occ, RUST_FILE, line);
    // Measured on 42fe00b4: `let` names are `local_binding`, not `definition`.
    assert_role(hit, "local_binding", "lets", "function");
}

#[test]
fn rust_split_const_name_stays_local_binding() {
    let json = rust_occurrences("AFTER_SPLIT");
    let occ = occurrences(&json);
    assert_eq!(json["total"], 1, "only the split const name: {occ:#?}");
    let line = unique_line(RUST_LIB, "const AFTER_SPLIT:");
    let hit = hit_at_line(occ, RUST_FILE, line);
    assert_role(hit, "local_binding", "AFTER_SPLIT", "const");
}

// ---------------------------------------------------------------------------
// TypeScript
// ---------------------------------------------------------------------------

const TS_FILE: &str = "handler.ts";

const TS_SRC: &str = r#"export const handler = targetSymbol;
const x = targetSymbol;
export function targetSymbol() {
  targetSymbol();
}
export const typed = {
  fn: targetSymbol, // same-line-fn-key
};
export const typedMulti = {
  fn:
    targetSymbol, // next-line-fn-key
};
"#;

fn ts_occurrences(identifier: &str) -> Value {
    Project::new(&[(TS_FILE, TS_SRC)]).occurrences_json(identifier)
}

fn ts_target_hits() -> Value {
    ts_occurrences("targetSymbol")
}

#[test]
fn ts_target_symbol_hit_count() {
    let json = ts_target_hits();
    let occ = occurrences(&json);
    assert_eq!(
        json["total"], 6,
        "one function, one call, four initializer reads: {occ:#?}"
    );
    assert_eq!(occ.len(), 6, "occurrences array length matches total");
}

#[test]
fn ts_export_const_rhs_is_reference() {
    let json = ts_target_hits();
    let line = unique_line(TS_SRC, "export const handler = targetSymbol;");
    let hit = hit_at_line(occurrences(&json), TS_FILE, line);
    // Measured on 42fe00b4: already `reference`. Exported const kind is `var`.
    assert_role(hit, "reference", "handler", "var");
}

#[test]
fn ts_const_rhs_is_reference() {
    let json = ts_target_hits();
    let line = unique_line(TS_SRC, "const x = targetSymbol;");
    let hit = hit_at_line(occurrences(&json), TS_FILE, line);
    assert_role(hit, "reference", "x", "variable");
}

#[test]
fn ts_fn_key_value_is_reference() {
    let json = ts_target_hits();
    let line = unique_line(TS_SRC, "same-line-fn-key");
    let hit = hit_at_line(occurrences(&json), TS_FILE, line);
    assert_role(hit, "reference", TS_FILE, "file");
}

#[test]
fn ts_fn_key_value_on_next_line_is_reference() {
    let json = ts_target_hits();
    let line = unique_line(TS_SRC, "next-line-fn-key");
    let hit = hit_at_line(occurrences(&json), TS_FILE, line);
    assert_role(hit, "reference", TS_FILE, "file");
}

#[test]
fn ts_function_item_stays_definition() {
    let json = ts_target_hits();
    let line = unique_line(TS_SRC, "export function targetSymbol()");
    let hit = hit_at_line(occurrences(&json), TS_FILE, line);
    assert_role(hit, "definition", "targetSymbol", "function");
}

#[test]
fn ts_call_in_function_body_stays_reference() {
    let json = ts_target_hits();
    let line = unique_line(TS_SRC, "targetSymbol();");
    let hit = hit_at_line(occurrences(&json), TS_FILE, line);
    assert_role(hit, "reference", "targetSymbol", "function");
}

#[test]
fn ts_handler_name_stays_definition() {
    let json = ts_occurrences("handler");
    let occ = occurrences(&json);
    assert_eq!(json["total"], 1, "only the exported const name: {occ:#?}");
    let line = unique_line(TS_SRC, "export const handler = targetSymbol;");
    let hit = hit_at_line(occ, TS_FILE, line);
    assert_role(hit, "definition", "handler", "var");
}

#[test]
fn ts_x_name_stays_mutation() {
    let json = ts_occurrences("x");
    let occ = occurrences(&json);
    assert_eq!(json["total"], 1, "only the const name: {occ:#?}");
    let line = unique_line(TS_SRC, "const x = targetSymbol;");
    let hit = hit_at_line(occ, TS_FILE, line);
    // Measured on 42fe00b4: `const x =` is classified as an assignment.
    assert_role(hit, "mutation", "x", "variable");
}

// ---------------------------------------------------------------------------
// JavaScript
// ---------------------------------------------------------------------------

const JS_FILE: &str = "handler.js";

const JS_SRC: &str = r#"export const handler = targetSymbol;
const x = targetSymbol;
export function targetSymbol() {
  targetSymbol();
}
const typed = {
  fn: targetSymbol, // same-line-fn-key
};
const typedMulti = {
  fn:
    targetSymbol, // next-line-fn-key
};
"#;

fn js_occurrences(identifier: &str) -> Value {
    Project::new(&[(JS_FILE, JS_SRC)]).occurrences_json(identifier)
}

fn js_target_hits() -> Value {
    js_occurrences("targetSymbol")
}

#[test]
fn js_target_symbol_hit_count() {
    let json = js_target_hits();
    let occ = occurrences(&json);
    assert_eq!(
        json["total"], 6,
        "one function, one call, four initializer reads: {occ:#?}"
    );
    assert_eq!(occ.len(), 6, "occurrences array length matches total");
}

#[test]
fn js_export_const_rhs_is_reference() {
    let json = js_target_hits();
    let line = unique_line(JS_SRC, "export const handler = targetSymbol;");
    let hit = hit_at_line(occurrences(&json), JS_FILE, line);
    assert_role(hit, "reference", "handler", "var");
}

#[test]
fn js_const_rhs_is_reference() {
    let json = js_target_hits();
    let line = unique_line(JS_SRC, "const x = targetSymbol;");
    let hit = hit_at_line(occurrences(&json), JS_FILE, line);
    assert_role(hit, "reference", "x", "variable");
}

#[test]
fn js_fn_key_value_is_reference() {
    let json = js_target_hits();
    let line = unique_line(JS_SRC, "same-line-fn-key");
    let hit = hit_at_line(occurrences(&json), JS_FILE, line);
    assert_role(hit, "reference", JS_FILE, "file");
}

#[test]
fn js_fn_key_value_on_next_line_is_reference() {
    let json = js_target_hits();
    let line = unique_line(JS_SRC, "next-line-fn-key");
    let hit = hit_at_line(occurrences(&json), JS_FILE, line);
    assert_role(hit, "reference", JS_FILE, "file");
}

#[test]
fn js_function_item_stays_definition() {
    let json = js_target_hits();
    let line = unique_line(JS_SRC, "function targetSymbol()");
    let hit = hit_at_line(occurrences(&json), JS_FILE, line);
    assert_role(hit, "definition", "targetSymbol", "function");
}

#[test]
fn js_call_in_function_body_stays_reference() {
    let json = js_target_hits();
    let line = unique_line(JS_SRC, "targetSymbol();");
    let hit = hit_at_line(occurrences(&json), JS_FILE, line);
    assert_role(hit, "reference", "targetSymbol", "function");
}

#[test]
fn js_binding_name_stays_definition() {
    let json = js_occurrences("handler");
    let occ = occurrences(&json);
    assert_eq!(json["total"], 1, "only the exported const name: {occ:#?}");
    let line = unique_line(JS_SRC, "export const handler = targetSymbol;");
    let hit = hit_at_line(occ, JS_FILE, line);
    assert_role(hit, "definition", "handler", "var");
}

#[test]
fn js_x_name_stays_mutation() {
    let json = js_occurrences("x");
    let occ = occurrences(&json);
    assert_eq!(json["total"], 1, "only the const name: {occ:#?}");
    let line = unique_line(JS_SRC, "const x = targetSymbol;");
    let hit = hit_at_line(occ, JS_FILE, line);
    // Measured on 42fe00b4: `const x =` is classified as an assignment.
    assert_role(hit, "mutation", "x", "variable");
}
