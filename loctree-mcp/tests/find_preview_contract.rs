//! Independent contract for the broad `find` preview served over stdio.
//!
//! A broad search answers with the complete counts, at most 20 lines and at
//! most 20 per-file counts on cut pages. Detailed fields require `full=true`.
//! These tests drive the real server binary over stdio.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::thread;

use serde_json::{Value, json};
use tempfile::TempDir;

const TOKEN: &str = "needle_tok";
const PREVIEW_LINES: usize = 20;
/// `file:line: ` prefix allowance plus 180 characters of context and one `…`.
const CONTEXT_CHARS_MAX: usize = 181;

// ---------------------------------------------------------------- fixtures

fn git_project() -> TempDir {
    let tmp = TempDir::new().expect("project dir");
    let status = Command::new("git")
        .args(["init", "-q"])
        .current_dir(tmp.path())
        .status()
        .expect("git init");
    assert!(status.success());
    fs::write(
        tmp.path().join("Cargo.toml"),
        "[package]\nname = \"preview-fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .expect("Cargo.toml");
    fs::create_dir_all(tmp.path().join("src")).expect("src dir");
    tmp
}

/// One Rust file per `(name, hits)` entry; every hit is a distinct constant
/// whose initializer is the search token.
fn project_with_hits(files: &[(&str, usize)]) -> TempDir {
    let tmp = git_project();
    let mut lib = String::new();
    for (name, hits) in files {
        let mut body = String::from("pub fn anchor() {}\n");
        for index in 0..*hits {
            body.push_str(&format!("pub const C{index}: &str = \"{TOKEN}\";\n"));
        }
        fs::write(tmp.path().join(format!("src/{name}.rs")), body).expect("write module");
        lib.push_str(&format!("pub mod {name};\n"));
    }
    fs::write(tmp.path().join("src/lib.rs"), lib).expect("write lib.rs");
    tmp
}

/// `helper` is defined once in `foo.rs`, called 21 times from `a`, `b`, `c`,
/// and taken as a parameter name once in `p.rs`.
fn symbols_project() -> TempDir {
    let tmp = git_project();
    fs::write(
        tmp.path().join("src/foo.rs"),
        "pub fn helper() -> usize { 1 }\n",
    )
    .expect("foo.rs");
    for file in ["a", "b", "c"] {
        let mut body = String::new();
        for index in 0..7 {
            body.push_str(&format!(
                "pub fn use_{file}_{index}() -> usize {{ crate::foo::helper() + {index} }}\n"
            ));
        }
        fs::write(tmp.path().join(format!("src/{file}.rs")), body).expect("caller file");
    }
    fs::write(
        tmp.path().join("src/p.rs"),
        "pub fn takes(helper: usize) -> usize { helper }\n",
    )
    .expect("p.rs");
    fs::write(
        tmp.path().join("src/lib.rs"),
        "pub mod foo;\npub mod a;\npub mod b;\npub mod c;\npub mod p;\n",
    )
    .expect("lib.rs");
    tmp
}

// ------------------------------------------------------------------ server

struct Server {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<std::process::ChildStdout>,
    stderr: Option<thread::JoinHandle<String>>,
    next_id: u64,
    _cache: Option<TempDir>,
}

impl Server {
    fn start() -> Self {
        let cache = TempDir::new().expect("cache dir");
        let path = cache.path().to_path_buf();
        let mut server = Self::start_with_cache(&path, false);
        server._cache = Some(cache);
        server
    }

    fn start_with_cache(cache: &Path, capture_stderr: bool) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_loctree-mcp"))
            .args(["--log-level", "error"])
            .env("LOCT_CACHE_DIR", cache)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(if capture_stderr {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .spawn()
            .expect("spawn loctree-mcp");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = BufReader::new(child.stdout.take().expect("stdout"));
        let stderr = child.stderr.take().map(|mut pipe| {
            thread::spawn(move || {
                let mut text = String::new();
                let _ = pipe.read_to_string(&mut text);
                text
            })
        });
        let mut server = Self {
            child,
            stdin,
            stdout,
            stderr,
            next_id: 1,
            _cache: None,
        };
        server.rpc(
            "initialize",
            json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "find-preview-contract", "version": "0.0.1" }
            }),
        );
        server.write(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        server
    }

    fn write(&mut self, value: Value) {
        writeln!(self.stdin, "{value}").expect("write request");
        self.stdin.flush().expect("flush request");
    }

    /// Send one request and wait for its answer. Every stdout line before it
    /// must itself be a JSON-RPC message: progress text on stdout would break
    /// the protocol and fails here.
    fn rpc(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.write(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        let mut line = String::new();
        for _ in 0..128 {
            line.clear();
            let bytes = self.stdout.read_line(&mut line).expect("read stdout");
            assert!(bytes > 0, "server exited before answering {method}");
            let message: Value = serde_json::from_str(&line)
                .unwrap_or_else(|error| panic!("non-JSON on stdout ({error}): {line}"));
            if message.get("id").and_then(Value::as_u64) == Some(id) {
                return message;
            }
        }
        panic!("no answer for {method}");
    }

    /// Raw text of the tool result, exactly as the agent receives it.
    fn call_raw(&mut self, tool: &str, arguments: Value) -> String {
        let answer = self.rpc("tools/call", json!({"name": tool, "arguments": arguments}));
        answer["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("{tool}: no text in {answer}"))
            .to_string()
    }

    fn find_raw(&mut self, project: &Path, mut arguments: Value) -> String {
        arguments["project"] = json!(project.to_string_lossy());
        arguments["force_no_git"] = json!(true);
        self.call_raw("find", arguments)
    }

    fn find(&mut self, project: &Path, arguments: Value) -> (String, Value) {
        let raw = self.find_raw(project, arguments);
        let value = serde_json::from_str(&raw).unwrap_or_else(|error| panic!("{error}: {raw}"));
        (raw, value)
    }

    fn tools(&mut self) -> Vec<Value> {
        self.rpc("tools/list", json!({}))["result"]["tools"]
            .as_array()
            .expect("tools array")
            .clone()
    }

    fn finish(mut self) -> String {
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.stderr
            .take()
            .map(|handle| handle.join().expect("stderr reader"))
            .unwrap_or_default()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn literal(name: &str) -> Value {
    json!({"name": name, "mode": "literal"})
}

fn lines_of(value: &Value) -> usize {
    value["lines"].as_array().map_or(0, Vec::len)
}

/// The context part of a preview line shaped `file:line: context`.
fn context_of(line: &str) -> &str {
    line.split_once(": ").map_or(line, |(_, context)| context)
}

/// JSON arrays retain the order in which the caller sees the ranked files.
fn by_file_in_text_order(raw: &str) -> Vec<(String, u64)> {
    let result: Value = serde_json::from_str(raw).expect("find JSON");
    result["by_file"]
        .as_array()
        .expect("by_file")
        .iter()
        .map(|entry| {
            (
                entry["file"].as_str().expect("file").to_owned(),
                entry["count"].as_u64().expect("count"),
            )
        })
        .collect()
}

fn file_counts(raw: &str) -> std::collections::BTreeMap<String, u64> {
    by_file_in_text_order(raw).into_iter().collect()
}

// ------------------------------------------------------------ the contract

#[test]
fn literal_preview_boundaries_zero_one_twenty_twentyone() {
    let mut server = Server::start();
    for hits in [0usize, 1, 20, 21] {
        let project = project_with_hits(&[("only", hits)]);
        let (raw, preview) = server.find(project.path(), literal(TOKEN));
        let matches = &preview;
        assert_eq!(preview["total"], hits, "{hits}: {raw}");
        assert_eq!(preview["complete"], hits <= PREVIEW_LINES, "{hits}: {raw}");
        assert_eq!(lines_of(&preview), hits.min(PREVIEW_LINES), "{hits}: {raw}");
        if hits == 0 {
            assert!(matches.get("lines").is_none(), "{raw}");
            let (_, details) = server.find(
                project.path(),
                json!({"name": TOKEN, "mode": "literal", "full": true}),
            );
            let details = &details["matches"];
            assert!(details["occurrences"].as_array().is_some_and(Vec::is_empty));
            assert!(
                details["suggested_next"]
                    .as_array()
                    .is_some_and(|items| !items.is_empty())
            );
        }
        if hits > PREVIEW_LINES {
            assert_eq!(matches["truncated"], true, "{raw}");
            assert_eq!(matches["files_matched"], 1, "{raw}");
            assert!(matches.get("files_omitted").is_none(), "{raw}");
            assert_eq!(file_counts(&raw)["src/only.rs"] as usize, hits, "{raw}");
        } else {
            assert!(
                matches.get("by_file").is_none() && matches.get("truncated").is_none(),
                "{raw}"
            );
        }
        assert!(
            matches.get("occurrences").is_none(),
            "a preview carries no detail rows ({hits}): {raw}"
        );

        // The same query with full=true agrees on every count.
        let (full_raw, full) = server.find(
            project.path(),
            json!({"name": TOKEN, "mode": "literal", "full": true, "group_by_file": true}),
        );
        assert_eq!(full["matches"]["files_matched"], usize::from(hits != 0));
        if hits > 0 {
            assert_eq!(full["matches"]["by_file"][0]["count"], hits);
        }
        assert_eq!(full["matches"]["total"], hits, "{full_raw}");
        assert_eq!(
            full["matches"]["occurrences"].as_array().map(Vec::len),
            Some(hits),
            "{full_raw}"
        );
        assert_eq!(full["matches"]["truncated"], false, "{full_raw}");
    }
}

#[test]
fn literal_preview_ties_are_deterministic_and_capped_at_twenty_files() {
    let names: Vec<String> = (0..25).map(|index| format!("f{index:02}")).collect();
    let files: Vec<(&str, usize)> = names.iter().map(|name| (name.as_str(), 1)).collect();
    let project = project_with_hits(&files);

    let mut first = Server::start();
    let (raw, preview) = first.find(project.path(), literal(TOKEN));
    let matches = &preview;
    assert_eq!(matches["total"], 25, "{raw}");
    assert_eq!(matches["files_matched"], 25, "{raw}");
    assert_eq!(matches["files_omitted"], 5, "{raw}");
    assert_eq!(lines_of(matches), 20, "{raw}");
    assert_eq!(matches["truncated"], true, "{raw}");
    let by_file = by_file_in_text_order(&raw);
    assert_eq!(by_file.len(), 20, "{raw}");
    assert!(by_file.iter().all(|(_, count)| *count == 1), "{raw}");

    // Same bytes from the warm server and from a fresh process: a tie never
    // reshuffles between runs.
    let (again, _) = first.find(project.path(), literal(TOKEN));
    assert_eq!(raw, again, "warm repeat differs");
    let mut second = Server::start();
    let (fresh, _) = second.find(project.path(), literal(TOKEN));
    assert_eq!(raw, fresh, "fresh process differs");
}

#[test]
fn literal_preview_keeps_the_heaviest_files_when_the_file_cap_cuts() {
    // 20 single-hit files sort before the two heavy ones by name; the cap must
    // still keep the heavy ones and drop two light files.
    let light: Vec<String> = (0..20).map(|index| format!("a{index:02}")).collect();
    let mut files: Vec<(&str, usize)> = light.iter().map(|name| (name.as_str(), 1)).collect();
    files.push(("zz_heavy_one", 3));
    files.push(("zz_heavy_two", 3));
    let project = project_with_hits(&files);

    let mut server = Server::start();
    let (raw, preview) = server.find(project.path(), literal(TOKEN));
    let matches = &preview;
    assert_eq!(matches["total"], 26, "{raw}");
    assert_eq!(matches["files_matched"], 22, "{raw}");
    assert_eq!(matches["files_omitted"], 2, "{raw}");
    let by_file = file_counts(&raw);
    assert_eq!(by_file["src/zz_heavy_one.rs"], 3, "{raw}");
    assert_eq!(by_file["src/zz_heavy_two.rs"], 3, "{raw}");
    let counts: Vec<u64> = by_file.into_values().collect();
    assert_eq!(counts.len(), 20, "{raw}");
    // 2 heavy files (3 each) and 18 light ones: visible counts add up to 24 of
    // the complete 26, and the two omitted files are the light ones.
    assert_eq!(counts.iter().sum::<u64>(), 24, "{raw}");
}

#[test]
fn preview_forwards_the_coverage_the_full_answer_states() {
    // A cut page must retain the scope counters. Check the full coverage
    // sentence and the universe on the published detail path.
    let project = project_with_hits(&[("main_file", 30)]);
    fs::create_dir_all(project.path().join("tests/fixtures")).unwrap();
    fs::write(
        project.path().join("tests/fixtures/sample.rs"),
        format!("pub const F: &str = \"{TOKEN}\";\n"),
    )
    .unwrap();
    fs::write(
        project.path().join("src/bundle.min.js"),
        format!("var a=\"{TOKEN}\";{}", "x=1;".repeat(2000)),
    )
    .unwrap();

    let mut server = Server::start();
    let (raw, preview) = server.find(project.path(), literal(TOKEN));
    let (full_raw, full) = server.find(
        project.path(),
        json!({"name": TOKEN, "mode": "literal", "full": true}),
    );
    for key in ["scope", "match_mode", "total"] {
        assert_eq!(
            preview[key], full["matches"][key],
            "preview and full disagree on {key}\npreview: {raw}\nfull: {full_raw}"
        );
    }
    assert_eq!(preview["complete"], false);
    assert!(preview.get("skipped").is_none());
    let matches = &full["matches"];
    assert_eq!(matches["universe"]["fixtures"]["files"], 1, "{raw}");
    assert_eq!(matches["scope"]["fixtures"], 1, "{raw}");
    assert_eq!(matches["scope"]["vendored"], 1, "{raw}");
    let coverage = matches["coverage_line"].as_str().unwrap();
    assert!(coverage.contains("scanned 5 of 5"), "{coverage}");
    assert!(coverage.contains("fixtures(1)"), "{coverage}");
    assert!(coverage.contains("vendored(1)"), "{coverage}");
    assert_eq!(matches["universe"]["scan_complete"], true, "{raw}");
}

#[test]
fn regex_alias_and_multi_literal_previews_agree_with_full_counts() {
    let project = project_with_hits(&[("one", 12), ("two", 12)]);
    let mut server = Server::start();
    for (label, arguments) in [
        ("regex", json!({"name": "needle_[a-z]+", "mode": "regex"})),
        (
            "occurrences alias",
            json!({"name": TOKEN, "mode": "occurrences"}),
        ),
        (
            "literal OR",
            json!({"name": format!("{TOKEN}|anchor"), "mode": "literal"}),
        ),
    ] {
        let (raw, preview) = server.find(project.path(), arguments.clone());
        let mut full_arguments = arguments;
        full_arguments["full"] = json!(true);
        let (full_raw, full) = server.find(project.path(), full_arguments);
        assert_eq!(
            preview["total"], full["matches"]["total"],
            "{label}\n{raw}\n{full_raw}"
        );
        assert_eq!(preview["truncated"], true, "{label}: {raw}");
        assert_eq!(lines_of(&preview), 20, "{label}: {raw}");
        if label == "regex" {
            assert_eq!(full["matches"]["match_mode"], "regex");
            assert!(preview.get("match_mode").is_none(), "{raw}");
        } else {
            assert_eq!(
                preview["match_mode"], full["matches"]["match_mode"],
                "{label}"
            );
        }
        assert!(
            full["matches"]["occurrences"].as_array().unwrap().len() >= 24,
            "{label}: full carries every row"
        );
    }
    let (raw, or_preview) = server.find(
        project.path(),
        json!({"name": format!("{TOKEN}|anchor"), "mode": "literal"}),
    );
    assert_eq!(or_preview["match_mode"], "multi_literal", "{raw}");
}

#[test]
fn explicit_full_keeps_the_detailed_path_with_narrowing() {
    let project = project_with_hits(&[("one", 30), ("two", 5)]);
    let mut server = Server::start();

    let (raw, limited) = server.find(
        project.path(),
        json!({"name": TOKEN, "mode": "literal", "full": true, "limit": 5}),
    );
    assert_eq!(
        limited["matches"]["occurrences"].as_array().map(Vec::len),
        Some(5),
        "{raw}"
    );
    assert_eq!(limited["matches"]["truncated"], true, "{raw}");
    assert!(limited["matches"].get("lines").is_none(), "{raw}");

    let (raw, paged) = server.find(
        project.path(),
        json!({"name": TOKEN, "mode": "literal", "full": true, "limit": 10, "offset": 30}),
    );
    assert_eq!(paged["matches"]["offset"], 30, "{raw}");
    assert!(paged["matches"].get("lines").is_none(), "{raw}");

    let (raw, scoped) = server.find(
        project.path(),
        json!({"name": TOKEN, "mode": "literal", "full": true, "file": "src/two.rs"}),
    );
    assert_eq!(scoped["matches"]["total"], 5, "{raw}");
    assert!(
        scoped["matches"].get("lines").is_none(),
        "file scope is detail: {raw}"
    );

    let (raw, by_lang) = server.find(
        project.path(),
        json!({"name": TOKEN, "mode": "literal", "full": true, "lang": "rs"}),
    );
    assert!(
        by_lang["matches"].get("lines").is_none(),
        "lang scope is detail: {raw}"
    );
    assert_eq!(by_lang["matches"]["total"], 35, "{raw}");

    let (raw, counted) = server.find(
        project.path(),
        json!({"name": TOKEN, "mode": "literal", "count_only": true}),
    );
    assert_eq!(counted["matches"]["total"], 35, "{raw}");
    assert!(counted["matches"].get("lines").is_none(), "{raw}");

    let (raw, grouped) = server.find(
        project.path(),
        json!({"name": TOKEN, "mode": "literal", "group_by_file": true}),
    );
    assert_eq!(grouped["total"], 35, "{raw}");
    assert!(grouped["by_file"].is_array(), "{raw}");
}

#[test]
fn hinted_parameters_exist_in_the_schema_and_do_what_the_hint_says() {
    let project = project_with_hits(&[("one", 30), ("two", 5)]);
    let mut server = Server::start();

    // The description names file, lang, limit and full; the
    // schema must offer every one of them.
    let tools = server.tools();
    let find = tools
        .iter()
        .find(|tool| tool["name"] == "find")
        .expect("find tool");
    let properties = find["inputSchema"]["properties"]
        .as_object()
        .expect("properties");
    for parameter in ["name", "mode", "file", "lang", "limit", "full"] {
        assert!(properties.contains_key(parameter), "find lacks {parameter}");
    }
    let opening: String = find["description"]
        .as_str()
        .unwrap()
        .split(". ")
        .take(3)
        .collect::<Vec<_>>()
        .join(". ");
    for parameter in ["name", "mode", "file", "lang", "limit", "full"] {
        assert!(
            opening.contains(parameter),
            "the opening of the find description must name {parameter}: {opening}"
        );
    }
    assert!(opening.contains("20"), "{opening}");

    let (raw, preview) = server.find(project.path(), literal(TOKEN));
    let hint = preview["hint"]
        .as_str()
        .expect("hint on a truncated preview");
    assert!(hint.contains("limit=1"), "{hint}");
    assert!(hint.contains("offset=20"), "{hint}");
    let (page_raw, page) = server.find(
        project.path(),
        json!({"name":TOKEN,"mode":"literal","offset":20}),
    );
    assert_eq!(lines_of(&page), 15, "{page_raw}");
    assert!(page_raw.len() < raw.len());
    assert!(!hint.contains("full=true"), "{hint}");
    assert_eq!(file_counts(&raw)["src/one.rs"], 30, "{raw}");

    let (raw, by_file) = server.find(
        project.path(),
        json!({"name": TOKEN, "mode": "literal", "file": "src/one.rs"}),
    );
    assert_eq!(by_file["total"], 30, "file narrows to its own count: {raw}");
    let (raw, by_lang) = server.find(
        project.path(),
        json!({"name": TOKEN, "mode": "literal", "lang": "rs"}),
    );
    assert_eq!(by_lang["total"], 35, "{raw}");
    let (raw, limit) = server.find(
        project.path(),
        json!({"name": TOKEN, "mode": "literal", "limit": 7}),
    );
    assert_eq!(limit["lines"].as_array().map(Vec::len), Some(7), "{raw}");
    let (raw, full) = server.find(
        project.path(),
        json!({"name": TOKEN, "mode": "literal", "full": true}),
    );
    assert_eq!(full["matches"]["total"], 35, "{raw}");
    assert_eq!(
        full["matches"]["occurrences"].as_array().map(Vec::len),
        Some(35),
        "{raw}"
    );
}

#[test]
fn full_true_over_the_response_budget_spills_the_complete_result_to_a_file() {
    // 220 rows with long contexts exceed the 38 000 character budget.
    let project = git_project();
    let mut body = String::new();
    for index in 0..220 {
        body.push_str(&format!(
            "pub const C{index}: &str = \"{TOKEN}\"; // {}\n",
            "padding ".repeat(12)
        ));
    }
    fs::write(project.path().join("src/lib.rs"), body).unwrap();

    let mut server = Server::start();
    let (raw, marker) = server.find(
        project.path(),
        json!({"name": TOKEN, "mode": "literal", "full": true}),
    );
    assert!(
        raw.chars().count() <= 38_000,
        "response over budget: {}",
        raw.len()
    );
    let path = marker
        .pointer("/full_payload/path")
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("over-budget full=true must point at the full payload: {raw}"));
    let spilled: Value =
        serde_json::from_str(&fs::read_to_string(path).expect("read payload")).expect("payload");
    assert_eq!(spilled["matches"]["total"], 220);
    assert_eq!(
        spilled["matches"]["occurrences"].as_array().map(Vec::len),
        Some(220)
    );
    assert_eq!(spilled["matches"]["truncated"], false);

    // The preview of the same query never needs a spill.
    let (preview_raw, preview) = server.find(project.path(), literal(TOKEN));
    assert!(
        preview.pointer("/full_payload/path").is_none(),
        "{preview_raw}"
    );
    assert!(
        preview_raw.chars().count() < 12_000,
        "{}",
        preview_raw.len()
    );
}

#[test]
fn symbols_preview_counts_symbols_and_parameters_like_the_full_answer() {
    let project = symbols_project();
    let mut server = Server::start();
    let (raw, preview) = server.find(project.path(), json!({"name": "helper"}));
    let (full_raw, full) = server.find(project.path(), json!({"name": "helper", "full": true}));

    let symbol_total = full["symbol_matches"]["count"]
        .as_u64()
        .expect("symbol count");
    let param_total = full["param_matches"]["count"]
        .as_u64()
        .expect("param count");
    assert_eq!(param_total, 1, "{full_raw}");
    assert_eq!(
        preview["total"].as_u64(),
        Some(symbol_total + param_total),
        "the preview total is symbols plus parameters\n{raw}\n{full_raw}"
    );
    assert_eq!(lines_of(&preview), 20, "{raw}");
    assert_eq!(preview["truncated"], true, "{raw}");
    assert_eq!(preview["files_matched"], full["files_matched"], "{raw}");
    assert_eq!(full["roles"]["definitions"], 1, "{full_raw}");
    assert_eq!(
        full["roles"]["usages"].as_u64().unwrap() + full["roles"]["imports"].as_u64().unwrap() + 1,
        symbol_total
    );
    assert_eq!(preview["complete"], false, "{raw}");
    assert!(full.get("universe").is_none() && preview.get("universe").is_none());
    assert!(
        preview.get("definitions").is_none() && preview.get("symbol_matches").is_none(),
        "a preview carries no detail rows: {raw}"
    );
    for line in preview["lines"].as_array().expect("lines") {
        let line = line.as_str().expect("line text");
        assert!(
            context_of(line).chars().count() <= CONTEXT_CHARS_MAX,
            "{line}"
        );
    }

    // `discover` shares the symbols preview: same counts, same cap.
    let (discover_raw, discover) = server.find(
        project.path(),
        json!({"name": "helper", "mode": "discover"}),
    );
    assert_eq!(discover["total"], preview["total"], "{discover_raw}");
    assert_eq!(lines_of(&discover), 20, "{discover_raw}");
    assert_eq!(discover["truncated"], true, "{discover_raw}");
    assert_eq!(discover, preview, "{discover_raw}");
}

#[test]
fn context_cut_is_made_on_a_character_boundary_and_marked() {
    // 142 ASCII characters after a 37 character prefix put the 180th
    // character on the first emoji; a byte cut at 180 would split it.
    let project = git_project();
    let line = format!(
        "pub const A: &str = \"{TOKEN}\"; // {}🦀🦀🦀🦀🦀",
        "x".repeat(142)
    );
    let mut body = String::new();
    for _ in 0..3 {
        body.push_str(&line);
        body.push('\n');
    }
    // A short context must come through untouched.
    body.push_str(&format!("pub const B: &str = \"{TOKEN}\";\n"));
    fs::write(project.path().join("src/lib.rs"), body).unwrap();

    let mut server = Server::start();
    let (raw, preview) = server.find(project.path(), literal(TOKEN));
    let lines: Vec<&str> = preview["lines"]
        .as_array()
        .expect("lines")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(lines.len(), 4, "{raw}");
    let cut: Vec<&&str> = lines.iter().filter(|line| line.ends_with('…')).collect();
    assert_eq!(cut.len(), 3, "three long contexts are cut: {raw}");
    for line in cut {
        let context = context_of(line);
        assert_eq!(context.chars().count(), CONTEXT_CHARS_MAX, "{line}");
        assert!(context.ends_with("🦀…"), "{line}");
    }
    let short = lines
        .iter()
        .find(|line| line.contains("const B"))
        .expect("short line");
    assert!(!short.ends_with('…'), "{short}");
}

#[test]
fn tree_description_names_parameters_that_exist_and_work() {
    let project = git_project();
    fs::create_dir_all(project.path().join("src/deep")).unwrap();
    fs::write(project.path().join("src/lib.rs"), "pub fn a() {}\n").unwrap();
    fs::write(project.path().join("src/deep/mod_x.rs"), "pub fn b() {}\n").unwrap();
    fs::write(project.path().join("README.md"), "# readme\n").unwrap();

    let mut server = Server::start();
    let tools = server.tools();
    let tree = tools
        .iter()
        .find(|tool| tool["name"] == "tree")
        .expect("tree tool");
    let properties = tree["inputSchema"]["properties"].as_object().unwrap();
    let opening = tree["description"]
        .as_str()
        .unwrap()
        .split(". ")
        .next()
        .unwrap()
        .to_string();
    for parameter in ["path_filter", "files_only", "paths", "depth"] {
        assert!(properties.contains_key(parameter), "tree lacks {parameter}");
        assert!(
            opening.contains(parameter),
            "opening sentence must name {parameter}: {opening}"
        );
    }

    let text = server.call_raw(
        "tree",
        json!({
            "project": project.path().to_string_lossy(),
            "force_no_git": true,
            "path_filter": "mod_x",
            "files_only": true,
        }),
    );
    assert!(text.contains("mod_x.rs"), "{text}");
    assert!(
        !text.contains("README.md") && !text.contains("lib.rs"),
        "{text}"
    );
}

#[test]
fn cold_scan_progress_goes_to_server_stderr_never_to_the_protocol_stream() {
    let project = project_with_hits(&[("only", 3)]);
    let cache = TempDir::new().unwrap();

    // Cold: the notice is on stderr, and stdout still carries only JSON-RPC
    // (Server::rpc fails on any other line).
    let mut cold = Server::start_with_cache(cache.path(), true);
    let (raw, answer) = cold.find(project.path(), literal(TOKEN));
    assert_eq!(answer["total"], 3, "{raw}");
    let cold_stderr = cold.finish();
    assert!(
        cold_stderr.contains("running initial scan"),
        "a cold query announces its scan on stderr: {cold_stderr:?}"
    );

    // Warm cache, new process: nothing to announce.
    let mut warm = Server::start_with_cache(cache.path(), true);
    let (_, answer) = warm.find(project.path(), literal(TOKEN));
    assert_eq!(answer["total"], 3);
    let warm_stderr = warm.finish();
    assert!(
        !warm_stderr.contains("running initial scan"),
        "a warm query must stay silent: {warm_stderr:?}"
    );
}

// ------------------------------------------------------------ regressions

/// The reader sees the truncation signal before any hits.
#[test]
fn truncation_signal_precedes_the_hits() {
    let project = project_with_hits(&[("only", 30)]);
    let mut server = Server::start();
    let raw = server.find_raw(project.path(), literal(TOKEN));
    let truncated = raw.find("\"truncated\"").expect("truncated key");
    let hint = raw.find("\"hint\"").expect("hint key");
    let first_hit = raw.find("\"lines\"").expect("lines key");
    assert!(
        truncated < first_hit && hint < first_hit,
        "truncated at byte {truncated}, hint at {hint}, first hit line at {first_hit}\n{raw}"
    );
}

/// Serialization preserves the descending file ranking.
#[test]
fn by_file_is_ordered_by_hit_count() {
    let project = project_with_hits(&[("alpha", 1), ("mid", 3), ("zeta", 5)]);
    let mut server = Server::start();
    let raw = server.find_raw(
        project.path(),
        json!({"name": TOKEN, "mode": "literal", "group_by_file": true}),
    );
    let order = by_file_in_text_order(&raw);
    let counts: Vec<u64> = order.iter().map(|(_, count)| *count).collect();
    assert_eq!(
        counts,
        vec![5, 3, 1],
        "by_file order in the text: {order:?}\n{raw}"
    );
}

/// A definition following many references must still be visible.
#[test]
fn symbols_preview_shows_the_definition_site() {
    let project = symbols_project();
    let mut server = Server::start();
    let (raw, preview) = server.find(project.path(), json!({"name": "helper"}));
    let (_, full) = server.find(project.path(), json!({"name":"helper", "full": true}));
    assert_eq!(full["roles"]["definitions"], 1, "{raw}");
    let shown = preview["lines"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .any(|line| line.starts_with("src/foo.rs:1:"));
    assert!(
        shown,
        "the single definition (src/foo.rs:1) is not among the 20 lines:\n{raw}"
    );
}
