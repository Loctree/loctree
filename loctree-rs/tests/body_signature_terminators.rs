//! `loct body` contract: where a bodiless item ends, and which `{` inside a
//! TypeScript generic list is a type object.
//!
//! Contract (coordinator's brief for the follow-up to the where-comma fix):
//!
//! A. `;` ends an item without a body, in every language outside the Python
//!    family. If the signature scan meets `;` at depth 0 before it finds the
//!    body `{`, the item ends there: `loct body` returns start..that line with
//!    `extent: "line"` and `truncated: false`. Depth 0 means outside `(…)`,
//!    `[…]` and a type-object `{…}`, outside strings and `//` comments.
//!    `<…>` does NOT protect `;` (Rust generics carry no `;` at their own
//!    depth, and in TS `n < 10;` is a comparison).
//! B. TS (`ts`/`tsx`/`mts`/`cts`) tracks `<…>`; JS stays as it is. In TS a `<`
//!    opens a generic only when the character right before it (no space) is a
//!    letter, digit, `_` or `$` (`pickFirst<`, `Promise<`); a spaced `n < 10`
//!    is a comparison and opens nothing. Rust tracks every `<`. A `{` inside an
//!    open `<…>` at paren depth 0 is a type object, not the body. A `>`
//!    preceded by `-` or `=` (`->`, `=>`) does not close `<`. The punctuation
//!    rule still applies (OR).
//!
//! Guards must hold before and after the repair. The JS and TS-ASI guards pin
//! values measured on 35895401 (unchanged by the repair), so that B cannot
//! leak into JS or into spaced TS comparisons. One `known_gap_` test pins a
//! result that is wrong on purpose: it records a case the contract leaves
//! uncovered, so any change to it is visible. It is not a contract.
//!
//! Every test pins `start_line`, `end_line`, `extent`, `truncated`,
//! `total_lines`, the last source line and the absence of the next item, via
//! `loct body <symbol> --json` on a tempdir fixture. Written from the
//! contract by a separate falsifier agent, not by the author of the repair.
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

    fn body_json(&self, symbol: &str) -> Value {
        let output = cargo_bin_cmd!("loct")
            .current_dir(self.root.path())
            .env("LOCT_CACHE_DIR", self.cache.path())
            .env("LOCT_OPEN_BROWSER", "0")
            .env(loctree::snapshot::LOCT_ALLOW_NON_GIT_ROOT_ENV, "1")
            .args(["body", symbol, "--json"])
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        serde_json::from_slice(&output).expect("body --json must be valid JSON")
    }
}

/// One expected body: inclusive 1-based lines, extent, not truncated.
struct Shape<'a> {
    start: u64,
    end: u64,
    extent: &'a str,
    /// Text of the last source line of the body (trimmed).
    last_line: &'a str,
}

const BRACE: &str = "brace";
const LINE: &str = "line";

/// Run `loct body` on a fixture and pin every body the symbol has in `file`.
/// `leaks` are identifiers of following items that no body may contain.
fn assert_bodies(
    files: &[(&str, &str)],
    symbol: &str,
    file: &str,
    shapes: &[Shape<'_>],
    leaks: &[&str],
) {
    let project = Project::new(files);
    let json = project.body_json(symbol);
    let bodies = json["bodies"]
        .as_array()
        .unwrap_or_else(|| panic!("response carries a `bodies` array: {json:#}"));
    let in_file: Vec<&Value> = bodies.iter().filter(|b| b["file"] == file).collect();
    assert_eq!(
        in_file.len(),
        shapes.len(),
        "{symbol}: expected {} definition(s) in {file}, got {json:#}",
        shapes.len()
    );

    for shape in shapes {
        let body = in_file
            .iter()
            .find(|b| b["start_line"] == shape.start)
            .unwrap_or_else(|| panic!("{symbol}: no body starting at {}: {json:#}", shape.start));
        let source = body["source"].as_str().unwrap_or("");
        let at = format!("{symbol}@{}", shape.start);

        assert_eq!(
            body["end_line"], shape.end,
            "{at}: end_line; source:\n{source}"
        );
        assert_eq!(
            body["extent"], shape.extent,
            "{at}: extent; source:\n{source}"
        );
        assert_eq!(
            body["truncated"], false,
            "{at}: truncated; source:\n{source}"
        );
        assert_eq!(
            body["total_lines"],
            shape.end - shape.start + 1,
            "{at}: total_lines must agree with start/end; source:\n{source}"
        );
        assert_eq!(
            source.lines().last().map(str::trim),
            Some(shape.last_line),
            "{at}: last source line; source:\n{source}"
        );
        for leaked in leaks {
            assert!(
                !source.contains(leaked),
                "{at}: body leaked into the next item ({leaked:?}); source:\n{source}"
            );
        }
    }
}

/// Single-definition shorthand.
fn assert_body(files: &[(&str, &str)], symbol: &str, shape: Shape<'_>, leaks: &[&str]) {
    let file = files[0].0;
    assert_bodies(files, symbol, file, &[shape], leaks);
}

// ===========================================================================
// A. `;` at depth 0 ends a bodiless item
// ===========================================================================

const RUST_TRAIT_DECL: &str = r#"pub trait Store {
    fn load_value<T>(&self) -> T
    where
        T: Default;

    fn save_value(&self) {
        let _ = 1;
    }
}
"#;

#[test]
fn a_rust_trait_method_with_where_clause_ends_at_its_semicolon() {
    assert_body(
        &[("src/store.rs", RUST_TRAIT_DECL)],
        "load_value",
        Shape {
            start: 2,
            end: 4,
            extent: LINE,
            last_line: "T: Default;",
        },
        &["save_value"],
    );
}

const RUST_EXTERN_DECL: &str = r#"extern "C" {
    pub fn ffi_write(
        fd: i32,
        buf: *const u8,
        len: usize,
    ) -> isize;

    pub fn ffi_flush(fd: i32) -> i32;
}

pub fn after_extern() -> u8 {
    0
}
"#;

#[test]
fn a_rust_extern_multiline_fn_declaration_ends_at_its_semicolon() {
    assert_body(
        &[("src/ffi.rs", RUST_EXTERN_DECL)],
        "ffi_write",
        Shape {
            start: 2,
            end: 6,
            extent: LINE,
            last_line: ") -> isize;",
        },
        &["ffi_flush", "after_extern"],
    );
}

const RUST_TYPE_ALIAS: &str = r#"pub struct Foo<T>(pub T);

pub type Alias =
    Foo<u8>;

pub fn after_alias() -> u8 {
    0
}
"#;

#[test]
fn a_rust_multiline_type_alias_ends_at_its_semicolon() {
    assert_body(
        &[("src/alias.rs", RUST_TYPE_ALIAS)],
        "Alias",
        Shape {
            start: 3,
            end: 4,
            extent: LINE,
            last_line: "Foo<u8>;",
        },
        &["after_alias"],
    );
}

/// `<` here is a comparison that never closes. `<…>` does not protect `;`, so
/// the const still ends on line 2.
const RUST_CONST_COMPARISON: &str = r#"pub const SMALL: bool =
    1 < 2;

pub fn after_small() -> bool {
    SMALL
}
"#;

#[test]
fn a_rust_multiline_const_with_unclosed_angle_ends_at_its_semicolon() {
    assert_body(
        &[("src/small.rs", RUST_CONST_COMPARISON)],
        "SMALL",
        Shape {
            start: 1,
            end: 2,
            extent: LINE,
            last_line: "1 < 2;",
        },
        &["after_small"],
    );
}

const TS_DECLARE_FUNCTION: &str = r#"declare function fetchRemote(
  url: string,
  retries: number,
): Promise<string>;

export function afterDeclare(): number {
  return 1;
}
"#;

#[test]
fn a_ts_multiline_declare_function_ends_at_its_semicolon() {
    assert_body(
        &[("src/remote.ts", TS_DECLARE_FUNCTION)],
        "fetchRemote",
        Shape {
            start: 1,
            end: 4,
            extent: LINE,
            last_line: "): Promise<string>;",
        },
        &["afterDeclare"],
    );
}

/// Two multi-line overload signatures, then the implementation. Each
/// signature ends at its own `;`; only the implementation has a brace body.
const TS_OVERLOADS: &str = r#"export function parseValue(
  input: string,
): number;
export function parseValue(
  input: number,
): number;
export function parseValue(input: string | number): number {
  return Number(input);
}

export function afterParse(): number {
  return 1;
}
"#;

#[test]
fn a_ts_multiline_overload_signatures_end_at_their_semicolons() {
    assert_bodies(
        &[("src/parse.ts", TS_OVERLOADS)],
        "parseValue",
        "src/parse.ts",
        &[
            Shape {
                start: 1,
                end: 3,
                extent: LINE,
                last_line: "): number;",
            },
            Shape {
                start: 4,
                end: 6,
                extent: LINE,
                last_line: "): number;",
            },
            Shape {
                start: 7,
                end: 9,
                extent: BRACE,
                last_line: "}",
            },
        ],
        &["afterParse"],
    );
}

const TS_ARROW_EXPRESSION: &str = r#"export const inc = (a: number) =>
  a + 1;

export function afterInc(): number {
  return 1;
}
"#;

#[test]
fn a_ts_multiline_arrow_expression_ends_at_its_semicolon() {
    assert_body(
        &[("src/inc.ts", TS_ARROW_EXPRESSION)],
        "inc",
        Shape {
            start: 1,
            end: 2,
            extent: LINE,
            last_line: "a + 1;",
        },
        &["afterInc"],
    );
}

const JS_MULTILINE_EXPRESSION: &str = r#"export const total =
  40 + 2;

export function afterTotal() {
  return 1;
}
"#;

#[test]
fn a_js_multiline_expression_ends_at_its_semicolon() {
    assert_body(
        &[("src/total.js", JS_MULTILINE_EXPRESSION)],
        "total",
        Shape {
            start: 1,
            end: 2,
            extent: LINE,
            last_line: "40 + 2;",
        },
        &["afterTotal"],
    );
}

/// A spaced `3 < 20` is a comparison and opens nothing in TS (B); the const
/// ends at its `;` (A).
const TS_COMPARISON_EXPRESSION: &str = r#"export const isTiny =
  3 < 20;

export function afterTiny(): number {
  return 1;
}
"#;

#[test]
fn a_ts_comparison_does_not_protect_the_semicolon() {
    assert_body(
        &[("src/tiny.ts", TS_COMPARISON_EXPRESSION)],
        "isTiny",
        Shape {
            start: 1,
            end: 2,
            extent: LINE,
            last_line: "3 < 20;",
        },
        &["afterTiny"],
    );
}

/// An unspaced `3<20` hugs a digit, so TS opens `<` (B) and nothing closes it.
/// `<…>` does not protect `;` (A): the const still ends on line 2.
const TS_UNSPACED_COMPARISON_EXPRESSION: &str = r#"export const isSmall =
  3<20;

export function afterSmall(): number {
  return 1;
}
"#;

#[test]
fn a_ts_unspaced_comparison_opens_angle_but_does_not_protect_the_semicolon() {
    assert_body(
        &[("src/small.ts", TS_UNSPACED_COMPARISON_EXPRESSION)],
        "isSmall",
        Shape {
            start: 1,
            end: 2,
            extent: LINE,
            last_line: "3<20;",
        },
        &["afterSmall"],
    );
}

// ===========================================================================
// B. TS tracks `<…>`: a `{` inside an open generic list is a type object
// ===========================================================================

const TS_GENERIC_CONSTRAINT_OBJECT: &str = r#"export function pickFirst<T extends { id: string }>(items: T[]): T {
  return items[0];
}

export function afterPick(): number {
  return 1;
}
"#;

#[test]
fn b_ts_constraint_object_in_generics_is_not_the_body() {
    assert_body(
        &[("src/pick.ts", TS_GENERIC_CONSTRAINT_OBJECT)],
        "pickFirst",
        Shape {
            start: 1,
            end: 3,
            extent: BRACE,
            last_line: "}",
        },
        &["afterPick"],
    );
}

/// Multi-line generic list; the constraint object also carries `;` members,
/// which sit inside a type object and therefore do not end the item (A).
const TS_MULTILINE_GENERIC_CONSTRAINT: &str = r#"export function mergeAll<
  T extends {
    id: string;
    tags: string[];
  },
>(items: T[]): T[] {
  return items.slice();
}

export function afterMerge(): number {
  return 1;
}
"#;

#[test]
fn b_ts_multiline_generic_constraint_object_is_not_the_body() {
    assert_body(
        &[("src/merge.ts", TS_MULTILINE_GENERIC_CONSTRAINT)],
        "mergeAll",
        Shape {
            start: 1,
            end: 8,
            extent: BRACE,
            last_line: "}",
        },
        &["afterMerge"],
    );
}

/// `=>` inside the open `<` does not close it, so `{ ok: boolean }` is still a
/// type object and the body is the `{` after `: void`.
const TS_ARROW_INSIDE_GENERICS: &str = r#"export function run<F extends (x: number) => { ok: boolean }>(f: F): void {
  f(1);
}

export function afterRun(): number {
  return 1;
}
"#;

#[test]
fn b_ts_fat_arrow_inside_generics_does_not_close_the_angle_bracket() {
    assert_body(
        &[("src/run.ts", TS_ARROW_INSIDE_GENERICS)],
        "run",
        Shape {
            start: 1,
            end: 3,
            extent: BRACE,
            last_line: "}",
        },
        &["afterRun"],
    );
}

// ===========================================================================
// Guards: green before and after the repair
// ===========================================================================

/// `;` inside `[…]` is an array length, not a terminator.
const RUST_ARRAY_RETURN: &str = r#"pub fn table() -> [u8; 4] {
    [0; 4]
}

pub fn after_table() -> u8 {
    0
}
"#;

#[test]
fn guard_rust_semicolon_in_array_return_type_keeps_the_body() {
    assert_body(
        &[("src/table.rs", RUST_ARRAY_RETURN)],
        "table",
        Shape {
            start: 1,
            end: 3,
            extent: BRACE,
            last_line: "}",
        },
        &["after_table"],
    );
}

/// `;` inside `[…]` in a where bound, rustfmt's trailing comma, body `{` on
/// its own line.
const RUST_ARRAY_WHERE_BOUND: &str = r#"pub fn sized_buffer<const N: usize>(seed: u8) -> u8
where
    [u8; N]: Sized,
{
    seed
}

pub fn after_sized_buffer() -> u8 {
    0
}
"#;

#[test]
fn guard_rust_semicolon_in_array_where_bound_keeps_the_body() {
    assert_body(
        &[("src/sized.rs", RUST_ARRAY_WHERE_BOUND)],
        "sized_buffer",
        Shape {
            start: 1,
            end: 6,
            extent: BRACE,
            last_line: "}",
        },
        &["after_sized_buffer"],
    );
}

/// `;` inside a parameter's object type sits in `(…)`.
const TS_PARAM_OBJECT_TYPE: &str = r#"export function configureOpts(opts: { a: number; b: string }) {
  return opts.a;
}

export function afterOpts(): number {
  return 1;
}
"#;

#[test]
fn guard_ts_semicolon_in_parameter_object_type_keeps_the_body() {
    assert_body(
        &[("src/opts.ts", TS_PARAM_OBJECT_TYPE)],
        "configureOpts",
        Shape {
            start: 1,
            end: 3,
            extent: BRACE,
            last_line: "}",
        },
        &["afterOpts"],
    );
}

/// `;` inside a return-type object sits in a type-object `{…}`.
const TS_RETURN_OBJECT_TYPE: &str = r#"export function makePair(): { a: number; b: string } {
  return { a: 1, b: "x" };
}

export function afterPair(): number {
  return 1;
}
"#;

#[test]
fn guard_ts_semicolon_in_return_object_type_keeps_the_body() {
    assert_body(
        &[("src/pair.ts", TS_RETURN_OBJECT_TYPE)],
        "makePair",
        Shape {
            start: 1,
            end: 3,
            extent: BRACE,
            last_line: "}",
        },
        &["afterPair"],
    );
}

const RUST_SINGLE_LINE_CONST: &str = r#"pub const CAP: usize = 200;

pub fn after_cap() -> usize {
    CAP
}
"#;

#[test]
fn guard_rust_single_line_const_stays_one_line() {
    assert_body(
        &[("src/cap.rs", RUST_SINGLE_LINE_CONST)],
        "CAP",
        Shape {
            start: 1,
            end: 1,
            extent: LINE,
            last_line: "pub const CAP: usize = 200;",
        },
        &["after_cap"],
    );
}

/// JS keeps its current behavior: `<` is a comparison and is not tracked.
/// Pinned value measured on 35895401: the first `{` after `?` opens the
/// "body", which closes on line 2 (1–2, `brace`).
const JS_COMPARISON_BEFORE_BRACE: &str = r#"export const check = n =>
  n < 10 ? { ok: true } : { ok: false }

export function afterCheck() {
  return 1;
}
"#;

#[test]
fn guard_js_comparison_before_brace_keeps_current_result() {
    assert_body(
        &[("src/check.js", JS_COMPARISON_BEFORE_BRACE)],
        "check",
        Shape {
            start: 1,
            end: 2,
            extent: BRACE,
            last_line: "n < 10 ? { ok: true } : { ok: false }",
        },
        &["afterCheck"],
    );
}

/// The leak detector for B: `n<10` hugs an identifier, which would open `<`
/// under TS rules. JS must not track it. Pinned value (35895401 and the
/// repair): 1–2, `brace`. If `<` tracking reached JS, both `{` would read as
/// type objects inside an unclosed `<` and the result would fall to a window.
const JS_UNSPACED_COMPARISON_BEFORE_BRACE: &str = r#"export const near = n =>
  n<10 ? { ok: true } : { ok: false }

export function afterNear() {
  return 1;
}
"#;

#[test]
fn guard_js_unspaced_comparison_before_brace_keeps_current_result() {
    assert_body(
        &[("src/near.js", JS_UNSPACED_COMPARISON_BEFORE_BRACE)],
        "near",
        Shape {
            start: 1,
            end: 2,
            extent: BRACE,
            last_line: "n<10 ? { ok: true } : { ok: false }",
        },
        &["afterNear"],
    );
}

/// TS in ASI style (no `;`): a spaced `n < 10` is a comparison and opens
/// nothing (B), so the result stays what it is on 35895401: 1–2, `brace`.
/// Without the adjacency rule, `<` would stay open, both `{` would read as
/// type objects and the result would fall to a window.
const TS_ASI_COMPARISON_BEFORE_BRACE: &str = r#"export const check = n =>
  n < 10 ? { ok: true } : { ok: false }

export function afterCheck(): number {
  return 1;
}
"#;

#[test]
fn guard_ts_asi_spaced_comparison_before_brace_keeps_current_result() {
    assert_body(
        &[("src/check.ts", TS_ASI_COMPARISON_BEFORE_BRACE)],
        "check",
        Shape {
            start: 1,
            end: 2,
            extent: BRACE,
            last_line: "n < 10 ? { ok: true } : { ok: false }",
        },
        &["afterCheck"],
    );
}

// ===========================================================================
// Known gap: pinned on purpose, NOT a contract
// ===========================================================================

/// KNOWN GAP, not a contract. A generic arrow whose `<` follows a space
/// (`= <T extends { id: string }>`) is outside B's adjacency rule, so the
/// constraint object `{ id: string }` is still taken for the body. The correct
/// extent would be 1–3 `brace`; the pinned value is the wrong one the repair
/// leaves (1–1 `brace`, closing on the constraint's `}`). This test exists so
/// that any change here, fix or further regression, is noticed. When the gap
/// is closed, replace the pin with 1–3.
const TS_SPACED_GENERIC_ARROW: &str = r#"export const firstId = <T extends { id: string }>(x: T) => {
  return x.id;
};

export function afterFirstId(): number {
  return 1;
}
"#;

#[test]
fn known_gap_ts_spaced_generic_arrow_takes_constraint_object_for_body() {
    assert_body(
        &[("src/first_id.ts", TS_SPACED_GENERIC_ARROW)],
        "firstId",
        Shape {
            start: 1,
            end: 1,
            extent: BRACE,
            last_line: "export const firstId = <T extends { id: string }>(x: T) => {",
        },
        &["afterFirstId", "return x.id"],
    );
}
