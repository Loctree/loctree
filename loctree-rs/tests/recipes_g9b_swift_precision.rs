//! G9b — Swift `implicit_symbol` precision.
//!
//! Temporary `.swift` fixtures only. These assertions are the contract for
//! the parallel fix: a name that appears only inside a block comment or a
//! multi-line string must not grow an edge, and a `private` / `fileprivate`
//! type must not be an implicit target or an exporter that makes a visible
//! twin ambiguous.
//!
//! Helpers `loct`, `snapshot_edges`, and `edge_str` are copied from
//! `tests/recipes_e5.rs`. They are private to that integration-test crate.
//!
//! 𝚅𝚒𝚋𝚎𝚌𝚛𝚊𝚏𝚝𝚎𝚍. with AI Agents by Vetcoders (c)2024-2026 LibraxisAI

use assert_cmd::Command;
use assert_cmd::cargo::cargo_bin_cmd;
use serde_json::Value;
use tempfile::TempDir;

/// Lines of `_ = alphaN + betaN + gammaN` placed before a trailing comment.
///
/// `parse_symbol_usages` stores one entry per identifier that is not a Swift
/// keyword and not a name this file exports, then returns once 1500 entries
/// are stored. Each padding line contributes three such identifiers. None of
/// them is a keyword, and the padding declares nothing, so 501 lines are
/// 1503 storable usages. The first 500 lines fill the cap. Line 501 hits
/// `out.len() >= 1500` and the scan returns before the comment that follows.
const PADDING_LINES: usize = 501;
const IDENTS_PER_PADDING_LINE: usize = 3;
const STORABLE_PADDING_USAGES: usize = PADDING_LINES * IDENTS_PER_PADDING_LINE;
const SYMBOL_USAGE_CAP: usize = 1500;
const _: () = assert!(STORABLE_PADDING_USAGES > SYMBOL_USAGE_CAP);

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

fn write_swift_fixture(files: &[(&str, &str)]) -> TempDir {
    let root = TempDir::new().expect("swift fixture dir");
    for (name, body) in files {
        std::fs::write(root.path().join(name), body).unwrap_or_else(|err| {
            panic!("write {name}: {err}");
        });
    }
    root
}

fn assert_no_implicit(edges: &[Value], from: &str, to: &str) {
    let hit = edges.iter().find(|edge| {
        edge_str(edge, "label") == Some("implicit_symbol")
            && edge_str(edge, "from") == Some(from)
            && edge_str(edge, "to") == Some(to)
    });
    assert!(
        hit.is_none(),
        "must not create an implicit_symbol edge {from} -> {to}, got edges: {edges:#?}"
    );
}

fn implicit_targets<'a>(edges: &'a [Value], from: &'a str) -> Vec<&'a str> {
    let mut targets: Vec<&str> = edges
        .iter()
        .filter(|edge| {
            edge_str(edge, "label") == Some("implicit_symbol")
                && edge_str(edge, "from") == Some(from)
        })
        .filter_map(|edge| edge_str(edge, "to"))
        .collect();
    targets.sort_unstable();
    targets.dedup();
    targets
}

const WIDGET_SWIFT: &str = "struct Widget {}\n";

/// Doc comment plus a nested block comment. `Widget` appears only here.
const WIDGET_ONLY_IN_COMMENTS: &str = "\
/**\n\
 * Widget-following indicator.\n\
 */\n\
/* outer /* Widget */ still comment */\n\
func noop() {}\n\
";

/// 501 lines, three storable identifiers each (`alphaN`, `betaN`, `gammaN`).
/// The file does not declare those names. See [`PADDING_LINES`].
fn usage_padding() -> String {
    let mut body = String::with_capacity(PADDING_LINES * 48);
    for n in 0..PADDING_LINES {
        body.push_str(&format!("_ = alpha{n} + beta{n} + gamma{n}\n"));
    }
    body
}

#[test]
fn g9b_block_comment_names_create_no_edge() {
    let mut past_cap = usage_padding();
    past_cap.push_str(WIDGET_ONLY_IN_COMMENTS);
    let deep = write_swift_fixture(&[
        ("Widget.swift", WIDGET_SWIFT),
        ("Bridge.swift", past_cap.as_str()),
    ]);
    assert_no_implicit(&snapshot_edges(deep.path()), "Bridge.swift", "Widget.swift");

    let near_top = write_swift_fixture(&[
        ("Widget.swift", WIDGET_SWIFT),
        ("Bridge.swift", WIDGET_ONLY_IN_COMMENTS),
    ]);
    assert_no_implicit(
        &snapshot_edges(near_top.path()),
        "Bridge.swift",
        "Widget.swift",
    );
}

#[test]
fn g9b_multiline_string_names_create_no_edge() {
    let copy = "\
let help = \"\"\"\n\
Open the Widget panel\n\
\"\"\"\n\
";
    let fixture = write_swift_fixture(&[("Widget.swift", WIDGET_SWIFT), ("Copy.swift", copy)]);
    assert_no_implicit(
        &snapshot_edges(fixture.path()),
        "Copy.swift",
        "Widget.swift",
    );
}

#[test]
fn g9b_private_nested_type_is_not_a_target() {
    // Same program as `actor Reader { private struct Cursor { var n = 0 } }`.
    // `RE_SWIFT_DECL` is anchored at column 0, so a single physical line never
    // records `Cursor`. Split onto declaration lines so the private nested
    // struct is actually an export the edge pass can target.
    let reader = "\
actor Reader {\n\
    private struct Cursor {\n\
        var n = 0\n\
    }\n\
}\n\
";
    let fixture = write_swift_fixture(&[
        ("Reader.swift", reader),
        ("User.swift", "func take(_ c: Cursor) {}\n"),
    ]);
    assert_no_implicit(
        &snapshot_edges(fixture.path()),
        "User.swift",
        "Reader.swift",
    );
}

#[test]
fn g9b_fileprivate_type_is_not_a_target() {
    let fixture = write_swift_fixture(&[
        ("A.swift", "fileprivate struct Helper {}\n"),
        ("B.swift", "let h = Helper()\n"),
    ]);
    assert_no_implicit(&snapshot_edges(fixture.path()), "B.swift", "A.swift");
}

#[test]
fn g9b_private_twin_does_not_make_visible_type_ambiguous() {
    let fixture = write_swift_fixture(&[
        ("A.swift", "private struct Token {}\n"),
        ("B.swift", "struct Token {}\n"),
        ("User.swift", "let t = Token()\n"),
    ]);
    let edges = snapshot_edges(fixture.path());
    assert_eq!(
        implicit_targets(&edges, "User.swift"),
        vec!["B.swift"],
        "User.swift implicit_symbol targets must be exactly B.swift, got edges: {edges:#?}"
    );
}
