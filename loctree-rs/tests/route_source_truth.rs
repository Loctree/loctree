//! Route declarations must be code at original source addresses.

use assert_cmd::cargo::cargo_bin_cmd;
use serde_json::Value;
use tempfile::TempDir;

fn routes_for(file: &str, source: &str) -> Value {
    let root = TempDir::new().expect("fixture root");
    let cache = TempDir::new().expect("private cache");
    std::fs::write(root.path().join(file), source).expect("fixture source");
    let output = cargo_bin_cmd!("loct")
        .current_dir(root.path())
        .env("LOCT_CACHE_DIR", cache.path())
        .env("LOCT_ALLOW_NON_GIT_ROOT", "1")
        .env("LOCT_NO_GITIGNORE", "1")
        .args(["routes", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    serde_json::from_slice(&output).expect("route JSON")
}

fn assert_routes(file: &str, source: &str, expected: &[(&str, &str, &str, &str)]) {
    let value = routes_for(file, source);
    let rows = value["routes"].as_array().expect("route rows");
    assert_eq!(rows.len(), expected.len(), "{value:#}");
    for (path, method, name, declaration) in expected {
        let row = rows
            .iter()
            .find(|row| row["path"] == *path)
            .expect("expected route");
        assert_eq!(row["method"], *method);
        assert_eq!(row["handler"], *name);
        assert_eq!(row["file"], file);
        let offset = source.find(declaration).expect("source declaration");
        let line = source[..offset]
            .bytes()
            .filter(|byte| *byte == b'\n')
            .count()
            + 1;
        assert_eq!(row["line"], line, "source-address mismatch: {row:#}");
    }
}

#[test]
fn rust_routes_are_code_at_original_addresses() {
    let source = r###"//! .route("/doc", get(doc))
/* outer .route("/block", get(block)) /* nested */ */
const EXAMPLE: &str = r##"
.route("/raw", get(raw))
"##;
const ESCAPED: &str = ".route(\"/escaped\", get(fake))";
#[cfg(test)]
mod excluded {
    // 雪 and braces inside a raw string cannot close this module.
    const EXAMPLE: &str = r#" } .route("/test-string", get(fake)) "#;
    fn test_router() {
        Router::new().route("/test", get(test_handler));
    }
}

// π: original line addresses survive the excluded region above.
fn app() {
    let app = Router::new()
        .route("/real", get(real_handler))
        .route(
            "/multiline",
            post(create_handler),
        );
}
"###;
    assert_routes(
        "regexes.rs",
        source,
        &[
            ("/real", "GET", "real_handler", ".route(\"/real\""),
            ("/multiline", "POST", "create_handler", "        .route(\n"),
        ],
    );
}

#[test]
fn python_routes_use_callee_arguments_and_original_addresses() {
    let source = r###"from fastapi import FastAPI, APIRouter
from flask import Blueprint
app = FastAPI()
router = APIRouter()
blueprint = Blueprint("site", __name__)
text = r'''
@app.get("/string")
def fake(): pass
'''
# @app.get("/comment")
@probe("H3b", "the .route( description is not a Flask registration")
def probe_handler(): pass
@probe("@app.get('/description')")
def other_probe(): pass

# 雪 π — a multiline decorator with a # inside the literal path.
@router.post(
    "/雪#fragment",
    description=".route('/not-the-path')",
)
async def create_handler(): pass

@app.get("/real")
def real_handler():
    """@app.get('/docstring')"""
    pass

@blueprint.route(
    rule="/flask",
    methods=["GET", "POST"],
)
def flask_handler(): pass
"###;
    assert_routes(
        "server.py",
        source,
        &[
            ("/雪#fragment", "POST", "create_handler", "@router.post("),
            ("/real", "GET", "real_handler", "@app.get(\"/real\")"),
            ("/flask", "GET,POST", "flask_handler", "@blueprint.route("),
        ],
    );
}

#[test]
fn typescript_express_routes_remain_an_unsupported_control() {
    let source = "import { Router } from 'express';\nexport const router = Router();\nrouter.get('/real', handler);\n";
    assert_routes("router.ts", source, &[]);
}

#[test]
fn python_route_arguments_are_literals_not_description_or_method_substrings() {
    let source = r###"@app.getter("/suffix")
def suffix(): pass
@probe("@app.post('/text')", route=".route('/text')")
def probe_handler(): pass
@app.get(path_variable, description="/not-a-path")
def dynamic(): pass
@app.get(f"/dynamic/{value}")
def interpolated(): pass
@bp.route("/dynamic-method", methods=METHODS)
def dynamic_methods(): pass
@bp.route("/not-literal", methods=[get_method()])
def nonliteral_method(): pass
@app.get("/class")
class NotAHandler: pass
@bp.route('/literal', methods=('get', 'post'))
def literal(): pass
@api_router.put(path=r'/raw')
def raw(): pass
"###;
    assert_routes(
        "probe.py",
        source,
        &[
            ("/literal", "GET,POST", "literal", "@bp.route('/literal'"),
            ("/raw", "PUT", "raw", "@api_router.put("),
        ],
    );
}

#[test]
fn rust_narrow_shapes_keep_chains_qualified_handlers_and_raw_literal_paths() {
    let source = r###"fn router() {
    Router::new()
        .route(r#"/雪"#, get(crate::handlers::list).post(create))
        .route("/quoted\"path", get(quoted))
        .route(path_variable, get(dynamic))
        .route("/closure", get(|| "not a named handler"))
        .route("/factory", get(factory()));
}
"###;
    assert_routes(
        "tests.rs",
        source,
        &[
            ("/雪", "GET", "crate::handlers::list", ".route(r#"),
            ("/quoted\"path", "GET", "quoted", ".route(\"/quoted"),
        ],
    );
}

#[test]
fn rust_cfg_test_regions_do_not_change_addresses_or_exclude_non_test_branches() {
    let excluded = "    // 雪 } string examples cannot end this module\n".repeat(512);
    let source = format!(
        r#"#[cfg(/* explanation */ test)]
mod excluded {{
{excluded}
    fn fixture() {{ Router::new().route("/excluded", get(fake)); }}
}}
#[cfg(all(test, feature = "server"))]
mod also_excluded {{
    fn fixture() {{ Router::new().route("/also-excluded", get(fake)); }}
}}
#[cfg(all(not(test), feature = "server"))]
fn production() {{
    Router::new().route("/production", get(real));
}}
#[cfg(any(test, feature = "server"))]
fn conditional() {{
    Router::new().route("/conditional", get(conditional));
}}
"#
    );
    assert_routes(
        "router.rs",
        &source,
        &[
            ("/production", "GET", "real", ".route(\"/production\""),
            (
                "/conditional",
                "GET",
                "conditional",
                ".route(\"/conditional\"",
            ),
        ],
    );
}

fn loct_routes(
    root: &std::path::Path,
    cache: &std::path::Path,
    args: &[&str],
) -> std::process::Output {
    cargo_bin_cmd!("loct")
        .current_dir(root)
        .env("LOCT_CACHE_DIR", cache)
        .env("LOCT_ALLOW_NON_GIT_ROOT", "1")
        .env("LOCT_NO_GITIGNORE", "1")
        .arg("routes")
        .args(args)
        .output()
        .expect("run loct routes")
}

/// Every label `collect_unified_routes` can emit, across Rust, Python, Swift
/// and Node analyzers.
const ROUTE_FRAMEWORKS: [&str; 10] = [
    "axum",
    "fastapi",
    "flask",
    "hummingbird",
    "loopback_http",
    "niohttp1",
    "nitro",
    "node_http",
    "stdlib_http",
    "vapor",
];

#[test]
fn unknown_route_framework_is_rejected_before_snapshot_acquisition() {
    let root = TempDir::new().expect("fixture root");
    let cache = TempDir::new().expect("private cache");
    std::fs::write(root.path().join("lib.rs"), "pub fn no_routes() {}\n").expect("source");

    let refused = loct_routes(root.path(), cache.path(), &["--framework", "nonexistent"]);
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        !refused.status.success(),
        "an unknown --framework must fail; stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("'nonexistent'") && stderr.contains("--framework"),
        "the diagnostic must name the rejected value:\n{stderr}"
    );
    for label in ROUTE_FRAMEWORKS {
        assert!(
            stderr.contains(label),
            "valid choice `{label}` missing from the diagnostic:\n{stderr}"
        );
    }
    let cache_entries: Vec<_> = std::fs::read_dir(cache.path())
        .expect("cache dir")
        .flatten()
        .map(|entry| entry.file_name())
        .collect();
    assert!(
        cache_entries.is_empty(),
        "a parser rejection must not acquire a snapshot: {cache_entries:?}"
    );

    // Guard (same on both revisions): known labels match case-insensitively
    // and an empty route set is still a success.
    for label in ROUTE_FRAMEWORKS {
        let mixed: String = label
            .chars()
            .enumerate()
            .map(|(i, c)| {
                if i % 2 == 0 {
                    c.to_ascii_uppercase()
                } else {
                    c
                }
            })
            .collect();
        let output = loct_routes(root.path(), cache.path(), &["--framework", &mixed]);
        assert!(
            output.status.success(),
            "known label `{mixed}` must succeed on an empty route set; stderr:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

/// Text output past the shared soft budget ends with the omitted line count and
/// advice that the command can actually follow: `routes` has no `--all`.
#[test]
fn oversized_routes_output_names_the_cut_without_all_advice() {
    let root = TempDir::new().expect("fixture root");
    let cache = TempDir::new().expect("private cache");
    let mut source = String::from("from fastapi import FastAPI\napp = FastAPI()\n");
    for i in 0..1200 {
        source.push_str(&format!(
            "@app.get(\"/users/{i}\")\ndef handler{i}(): pass\n"
        ));
    }
    std::fs::write(root.path().join("api.py"), source).expect("fixture source");

    let output = loct_routes(root.path(), cache.path(), &[]);
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let tail = stdout.lines().last().expect("routes output");
    assert!(
        tail.starts_with("... (+")
            && tail.contains("more lines cut by the 32768-byte output budget"),
        "oversized output must end with the omitted line count: {tail}"
    );
    assert!(
        tail.ends_with("narrow the query)") && !stdout.contains("--all"),
        "the cutoff must not advise an unsupported --all flag: {tail}"
    );

    // Guard (same on both revisions): short output is printed whole.
    let short_root = TempDir::new().expect("short fixture root");
    std::fs::write(
        short_root.path().join("api.py"),
        "from fastapi import FastAPI\napp = FastAPI()\n@app.get(\"/one\")\ndef one(): pass\n",
    )
    .expect("short source");
    let short = loct_routes(short_root.path(), cache.path(), &[]);
    assert!(short.status.success());
    let short_stdout = String::from_utf8_lossy(&short.stdout);
    assert!(
        short_stdout.contains("/one") && !short_stdout.contains("output budget"),
        "short output must be unchanged:\n{short_stdout}"
    );
}
