//! `loct body` contract: which `{` in a signature opens the body.
//!
//! Source of truth is the CHANGELOG [Unreleased] entry for `loct body` on Rust,
//! not the implementation:
//!
//! - Rust: a signature `{` is a type/const block only when it is nested in
//!   generic `<…>` or array `[…]` brackets. `->` is not a closing bracket.
//!   Every other depth-0 `{` opens the body. In particular the `{` that follows
//!   rustfmt's trailing comma after a multi-line `where` clause is the body,
//!   and the body ends at its own `}`, never in the next item.
//! - TS/JS keep the previous punctuation rule: a `{` after `:` in a return
//!   type annotation is a type object, not the body.
//!
//! Every test pins `start_line`, `end_line`, `extent` and `truncated` from
//! `loct body <symbol> --json`, run through the real binary on a tempdir
//! fixture. They were written from the CHANGELOG contract by a separate
//! falsifier agent, before it read the fix's own unit test
//! (`rust_where_clause_trailing_comma_opens_the_body` in `src/body.rs`).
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

/// The expected shape of one body: inclusive 1-based lines, brace extent,
/// not truncated.
struct Expect<'a> {
    file: &'a str,
    symbol: &'a str,
    start: u64,
    end: u64,
    /// Text of the last source line of the body (trimmed).
    last_line: &'a str,
    /// Identifiers that belong to the next item and must not leak into the body.
    must_not_contain: &'a [&'a str],
}

/// Run `loct body` on a single-file fixture and pin the full extent contract.
fn assert_body(files: &[(&str, &str)], expect: Expect<'_>) {
    let project = Project::new(files);
    let json = project.body_json(expect.symbol);
    let bodies = json["bodies"]
        .as_array()
        .unwrap_or_else(|| panic!("response carries a `bodies` array: {json:#}"));
    let matching: Vec<&Value> = bodies.iter().filter(|b| b["file"] == expect.file).collect();
    assert_eq!(
        matching.len(),
        1,
        "expected exactly one body for {} in {}, got {json:#}",
        expect.symbol,
        expect.file
    );
    let body = matching[0];
    let source = body["source"].as_str().unwrap_or("");

    assert_eq!(
        body["start_line"], expect.start,
        "{}: start_line; source:\n{source}",
        expect.symbol
    );
    assert_eq!(
        body["end_line"], expect.end,
        "{}: end_line must be the body's own closing brace; source:\n{source}",
        expect.symbol
    );
    assert_eq!(
        body["extent"], "brace",
        "{}: extent; source:\n{source}",
        expect.symbol
    );
    assert_eq!(
        body["truncated"], false,
        "{}: truncated; source:\n{source}",
        expect.symbol
    );
    assert_eq!(
        body["total_lines"],
        expect.end - expect.start + 1,
        "{}: total_lines must agree with start/end; source:\n{source}",
        expect.symbol
    );
    assert_eq!(
        source.lines().last().map(str::trim),
        Some(expect.last_line),
        "{}: last source line; source:\n{source}",
        expect.symbol
    );
    for leaked in expect.must_not_contain {
        assert!(
            !source.contains(leaked),
            "{}: body leaked into the next item ({leaked:?}); source:\n{source}",
            expect.symbol
        );
    }
}

// ---------------------------------------------------------------------------
// Rust: where clause closed by rustfmt's trailing comma
// ---------------------------------------------------------------------------

/// The codescribe shape: a method in an impl, a multi-line where clause with a
/// trailing comma (and an `->` inside a bound), the body `{` on its own line,
/// then another method.
const RUST_CONTROLLER: &str = r#"pub struct Controller;

impl Controller {
    pub fn process_terminal_stop_error<E, F>(
        &mut self,
        error: E,
        report: F,
    ) -> Result<(), E>
    where
        E: std::fmt::Debug,
        F: FnOnce(&E) -> String,
    {
        let message = report(&error);
        if message.is_empty() {
            return Err(error);
        }
        Ok(())
    }

    pub fn next_item(&self) -> u8 {
        7
    }
}
"#;

#[test]
fn rust_method_where_trailing_comma_ends_at_its_own_brace() {
    assert_body(
        &[("src/controller.rs", RUST_CONTROLLER)],
        Expect {
            file: "src/controller.rs",
            symbol: "process_terminal_stop_error",
            start: 4,
            end: 18,
            last_line: "}",
            must_not_contain: &["next_item"],
        },
    );
}

const RUST_FREE_WHERE_COMMA: &str = r#"pub fn clone_count<T>(value: T) -> usize
where
    T: Clone,
{
    let _copy = value.clone();
    1
}

pub fn following_item() -> usize {
    2
}
"#;

#[test]
fn rust_free_fn_where_trailing_comma_does_not_swallow_next_fn() {
    assert_body(
        &[("src/lib.rs", RUST_FREE_WHERE_COMMA)],
        Expect {
            file: "src/lib.rs",
            symbol: "clone_count",
            start: 1,
            end: 7,
            last_line: "}",
            must_not_contain: &["following_item"],
        },
    );
}

/// Regression guard: without the trailing comma the `{` follows an identifier,
/// which both the old and the new rule read as the body.
const RUST_WHERE_NO_COMMA: &str = r#"pub fn no_trailing_comma<T>(value: T) -> usize
where
    T: Clone + Default
{
    let _copy = value.clone();
    1
}

pub fn after_no_trailing_comma() -> usize {
    2
}
"#;

#[test]
fn rust_where_without_trailing_comma_ends_at_its_own_brace() {
    assert_body(
        &[("src/lib.rs", RUST_WHERE_NO_COMMA)],
        Expect {
            file: "src/lib.rs",
            symbol: "no_trailing_comma",
            start: 1,
            end: 7,
            last_line: "}",
            must_not_contain: &["after_no_trailing_comma"],
        },
    );
}

// ---------------------------------------------------------------------------
// Rust: const blocks nested in `<…>` and `[…]` are not the body
// ---------------------------------------------------------------------------

/// `{ 2 + 2 }` is a const generic argument inside `<…>`; the body is the
/// following `{`.
const RUST_CONST_GENERIC_RETURN: &str = r#"pub struct Buf<const N: usize>;

pub fn make_buf() -> Buf<{ 2 + 2 }> {
    Buf
}

pub fn after_buf() -> u8 {
    0
}
"#;

#[test]
fn rust_const_block_in_generic_return_type_is_not_the_body() {
    assert_body(
        &[("src/buf.rs", RUST_CONST_GENERIC_RETURN)],
        Expect {
            file: "src/buf.rs",
            symbol: "make_buf",
            start: 3,
            end: 5,
            last_line: "}",
            must_not_contain: &["after_buf"],
        },
    );
}

/// A const block inside a where-clause bound, then rustfmt's trailing comma,
/// then the body `{` on its own line.
const RUST_CONST_GENERIC_WHERE: &str = r#"pub struct Buf<const N: usize>;

pub fn bounded_by_const_block<T>(value: T) -> T
where
    T: Clone,
    Buf<{ 4 }>: Sized,
{
    value.clone()
}

pub fn after_bounded() -> u8 {
    0
}
"#;

#[test]
fn rust_const_block_in_where_bound_then_trailing_comma_opens_the_body() {
    assert_body(
        &[("src/buf.rs", RUST_CONST_GENERIC_WHERE)],
        Expect {
            file: "src/buf.rs",
            symbol: "bounded_by_const_block",
            start: 3,
            end: 9,
            last_line: "}",
            must_not_contain: &["after_bounded"],
        },
    );
}

/// `->` inside the generic list must not close `<`: `{ 3 }` is still nested in
/// `Wrap<…>` after `fn() -> u8`. If `->` closed the bracket, `{ 3 }` would sit
/// at depth 0 and be taken for the body.
const RUST_ARROW_INSIDE_GENERICS: &str = r#"pub struct Wrap<T, const N: usize>(pub T);

pub fn wrap_constant() -> Wrap<fn() -> u8, { 3 }>
{
    fn three() -> u8 {
        3
    }
    Wrap(three)
}

pub fn after_wrap() -> u8 {
    0
}
"#;

#[test]
fn rust_arrow_inside_generics_does_not_close_the_angle_bracket() {
    assert_body(
        &[("src/wrap.rs", RUST_ARROW_INSIDE_GENERICS)],
        Expect {
            file: "src/wrap.rs",
            symbol: "wrap_constant",
            start: 3,
            end: 9,
            last_line: "}",
            must_not_contain: &["after_wrap"],
        },
    );
}

/// The same `->`-inside-generics shape in a where bound closed by rustfmt's
/// trailing comma: `{ 2 }` stays nested in `Pair<…>`, and the body is the `{`
/// on its own line.
const RUST_ARROW_INSIDE_GENERICS_WHERE: &str = r#"pub struct Pair<T, const N: usize>(pub T);

pub fn pair_bounded<T>(value: T) -> T
where
    T: Copy,
    Pair<fn() -> u8, { 2 }>: Sized,
{
    value
}

pub fn after_pair() -> u8 {
    0
}
"#;

#[test]
fn rust_arrow_inside_generics_in_where_bound_does_not_close_the_angle_bracket() {
    assert_body(
        &[("src/pair.rs", RUST_ARROW_INSIDE_GENERICS_WHERE)],
        Expect {
            file: "src/pair.rs",
            symbol: "pair_bounded",
            start: 3,
            end: 9,
            last_line: "}",
            must_not_contain: &["after_pair"],
        },
    );
}

/// `{ 2 + 2 }` is an array length inside `[…]`, at paren depth 0 in the return
/// type; the body is the following `{`.
const RUST_CONST_BLOCK_IN_ARRAY: &str = r#"pub fn fill_four(seed: u8) -> [u8; { 2 + 2 }] {
    [seed; { 2 + 2 }]
}

pub fn after_fill() -> u8 {
    0
}
"#;

#[test]
fn rust_const_block_in_array_return_type_is_not_the_body() {
    assert_body(
        &[("src/fill.rs", RUST_CONST_BLOCK_IN_ARRAY)],
        Expect {
            file: "src/fill.rs",
            symbol: "fill_four",
            start: 1,
            end: 3,
            last_line: "}",
            must_not_contain: &["after_fill"],
        },
    );
}

/// The same array const block inside a where bound, closed by rustfmt's
/// trailing comma, body `{` on its own line.
const RUST_CONST_BLOCK_IN_ARRAY_WHERE: &str = r#"pub fn sized_by_array<T>(value: T) -> T
where
    T: Copy,
    [u8; { 2 + 2 }]: Sized,
{
    value
}

pub fn after_sized() -> u8 {
    0
}
"#;

#[test]
fn rust_const_block_in_array_where_bound_then_trailing_comma_opens_the_body() {
    assert_body(
        &[("src/sized.rs", RUST_CONST_BLOCK_IN_ARRAY_WHERE)],
        Expect {
            file: "src/sized.rs",
            symbol: "sized_by_array",
            start: 1,
            end: 7,
            last_line: "}",
            must_not_contain: &["after_sized"],
        },
    );
}

// ---------------------------------------------------------------------------
// Rust: `->` in the return type is not a closing bracket
// ---------------------------------------------------------------------------

/// Two `->` with no `<` open and the body `{` on its own line. An `->` that
/// counted as `>` would unbalance the bracket depth before the body.
const RUST_ARROW_RETURN_NEXT_LINE: &str = r#"pub fn make_greeter(name: String) -> impl Fn() -> String + 'static
{
    let greeting = name;
    move || {
        greeting.clone()
    }
}

pub fn after_greeter() -> u8 {
    0
}
"#;

#[test]
fn rust_arrow_return_type_with_body_brace_on_next_line() {
    assert_body(
        &[("src/greet.rs", RUST_ARROW_RETURN_NEXT_LINE)],
        Expect {
            file: "src/greet.rs",
            symbol: "make_greeter",
            start: 1,
            end: 7,
            last_line: "}",
            must_not_contain: &["after_greeter"],
        },
    );
}

/// `->` inside a generic bound in the where clause, the where clause closed by
/// a trailing comma. An `->` that closed `<` would leave depth negative or
/// shifted when the body `{` arrives.
const RUST_ARROW_IN_WHERE_GENERIC: &str = r#"pub fn apply_boxed<F>(f: F) -> u8
where
    F: Into<Box<dyn Fn() -> u8>>,
{
    let boxed: Box<dyn Fn() -> u8> = f.into();
    boxed()
}

pub fn after_apply() -> u8 {
    0
}
"#;

#[test]
fn rust_arrow_inside_where_generic_then_trailing_comma_opens_the_body() {
    assert_body(
        &[("src/apply.rs", RUST_ARROW_IN_WHERE_GENERIC)],
        Expect {
            file: "src/apply.rs",
            symbol: "apply_boxed",
            start: 1,
            end: 7,
            last_line: "}",
            must_not_contain: &["after_apply"],
        },
    );
}

// ---------------------------------------------------------------------------
// Rust: `{` inside the parameter list (struct pattern) is not the body
// ---------------------------------------------------------------------------

/// A struct pattern in parameter position is valid Rust and its `{` is nested
/// in `(…)`. The contract says "depth-0 `{`"; a `{` inside parentheses is not
/// at depth 0, so the body is the `{` after `-> u32`.
const RUST_STRUCT_PATTERN_PARAM: &str = r#"pub struct Rect {
    pub w: u32,
    pub h: u32,
}

pub fn area(Rect { w, h }: Rect) -> u32 {
    w * h
}

pub fn after_area() -> u32 {
    0
}
"#;

#[test]
fn rust_struct_pattern_in_parameters_is_not_the_body() {
    assert_body(
        &[("src/rect.rs", RUST_STRUCT_PATTERN_PARAM)],
        Expect {
            file: "src/rect.rs",
            symbol: "area",
            start: 6,
            end: 8,
            last_line: "}",
            must_not_contain: &["after_area"],
        },
    );
}

// ---------------------------------------------------------------------------
// TS/JS: the punctuation rule stays
// ---------------------------------------------------------------------------

/// Pinned result: the body is the real function body, lines 1–3.
///
/// Why this case: the return type `{ x: number; y: number }` is a `{` at
/// paren/angle/bracket depth 0, after `:`. The TS/JS punctuation rule reads a
/// `{` after `:` as a type object and keeps looking. The Rust rule would read
/// it as the body (it is not nested in `<…>` or `[…]`) and end at line 1. The
/// contract keeps the punctuation rule for TS/JS, and that is also the only
/// correct reading of this source.
const TS_RETURN_TYPE_OBJECT: &str = r#"export function makePoint(a: number, b: number): { x: number; y: number } {
  return { x: a, y: b };
}

export function afterPoint(): number {
  return 1;
}
"#;

#[test]
fn ts_return_type_object_after_colon_is_not_the_body() {
    assert_body(
        &[("src/point.ts", TS_RETURN_TYPE_OBJECT)],
        Expect {
            file: "src/point.ts",
            symbol: "makePoint",
            start: 1,
            end: 3,
            last_line: "}",
            must_not_contain: &["afterPoint"],
        },
    );
}

/// Pinned result: lines 1–7. The multi-line object return type (lines 3–5)
/// opens after `):` at depth 0. Under the Rust rule it would become the body
/// and end at line 5.
const TS_MULTILINE_RETURN_TYPE_OBJECT: &str = r#"export function configure(
  name: string,
): {
  name: string;
} {
  return { name };
}

export function afterConfigure(): number {
  return 1;
}
"#;

#[test]
fn ts_multiline_return_type_object_is_not_the_body() {
    assert_body(
        &[("src/configure.ts", TS_MULTILINE_RETURN_TYPE_OBJECT)],
        Expect {
            file: "src/configure.ts",
            symbol: "configure",
            start: 1,
            end: 7,
            last_line: "}",
            must_not_contain: &["afterConfigure"],
        },
    );
}

/// JS guard, not a discriminator: a destructured parameter with an object
/// default sits inside `(…)`, where both rules agree. Pinned result: lines 1–3.
const JS_DESTRUCTURED_DEFAULT: &str = r#"export function draw(ctx, { x, y } = { x: 0, y: 0 }) {
  ctx.moveTo(x, y);
}

export function afterDraw() {
  return 0;
}
"#;

#[test]
fn js_destructured_default_parameter_is_not_the_body() {
    assert_body(
        &[("src/draw.js", JS_DESTRUCTURED_DEFAULT)],
        Expect {
            file: "src/draw.js",
            symbol: "draw",
            start: 1,
            end: 3,
            last_line: "}",
            must_not_contain: &["afterDraw"],
        },
    );
}
