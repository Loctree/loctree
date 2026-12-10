//! Product event diagnostics are bounded source evidence, never removal authority.
use serde_json::Value;
use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

fn run(root: &Path, cache: &Path, args: &[&str]) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_loct"))
        .current_dir(root)
        .env("LOCT_CACHE_DIR", cache)
        .env(loctree::snapshot::LOCT_ALLOW_NON_GIT_ROOT_ENV, "1")
        .env("LOCT_OPEN_BROWSER", "0")
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{:?}: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&output.stdout)))
}

#[test]
fn d30_cli_event_evidence_agrees_across_events_pipelines_and_sarif() {
    let root = TempDir::new().unwrap();
    let cache = TempDir::new().unwrap();
    std::fs::create_dir_all(root.path().join("src")).unwrap();
    std::fs::create_dir_all(root.path().join("tests/fixtures")).unwrap();
    std::fs::create_dir_all(root.path().join("vendor")).unwrap();
    std::fs::write(
        root.path().join("src/events.ts"),
        r#"
import { emit, listen } from '@tauri-apps/api/event';
emit('review-me');
emit('paired'); listen('paired', () => {});
listen('listener-only', () => {});
emit(resolveName()); emit(events.current);
emit(`dynamic:${id}`);
emit('a-b'); listen('a_b', () => {});
"#,
    )
    .unwrap();
    std::fs::write(
        root.path().join("tests/fixtures/input.ts"),
        "emit('fixture-noise');",
    )
    .unwrap();
    std::fs::write(
        root.path().join("vendor/dependency.js"),
        "emit('vendor-noise'); listen('review-me', () => {});",
    )
    .unwrap();
    // Actual bundled source and the exact Rust regex-source counterexample.
    std::fs::write(
        root.path().join("src/graph.js"),
        include_str!("../src/analyzer/assets/cose-base.js"),
    )
    .unwrap();
    std::fs::write(
        root.path().join("src/regexes.rs"),
        include_str!("../src/analyzer/regexes.rs"),
    )
    .unwrap();
    let bundle = format!(
        "const padding = '{}'; bus.emit('embedded-vendor');",
        "x".repeat(6000)
    );
    std::fs::write(
        root.path().join("page.html"),
        format!("<script>{bundle}</script>\n<script>emit('inline-authored');</script>"),
    )
    .unwrap();
    let summary = run(root.path(), cache.path(), &["pipelines", "--json"]);
    let events = &summary["events"];
    let ghosts = events["ghostEmits"].as_array().unwrap();
    let orphans = events["orphanListeners"].as_array().unwrap();
    assert!(ghosts.iter().any(|g| g["name"] == "review-me"
        && g["recommendation"] == "verify_runtime_consumers"
        && g["action"] == "REVIEW"));
    assert!(ghosts.iter().any(|g| g["name"] == "inline-authored"));
    assert!(
        ghosts.iter().any(|g| g["name"] == "a-b"),
        "punctuation is identity"
    );
    assert!(
        ghosts
            .iter()
            .any(|g| g["recommendation"] == "verify_dynamic_value" && g["confidence"] == "low")
    );
    assert!(orphans.iter().any(|g| g["name"] == "listener-only"));
    assert!(orphans.iter().any(|g| g["name"] == "a_b"));
    assert!(
        ghosts
            .iter()
            .all(|g| g["confidence"] != "high" && g["recommendation"] != "safe_to_remove")
    );
    assert!(!events.to_string().contains("vendor-noise"));
    assert!(!events.to_string().contains("fixture-noise"));
    assert!(!events.to_string().contains("embedded-vendor"));
    assert!(
        events["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["name"] == "paired" && i["status"] == "ok")
    );
    let bridges = run(
        root.path(),
        cache.path(),
        &["events", "--json", "--no-scan"],
    );
    let names: Vec<_> = bridges
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"review-me"));
    assert!(!names.contains(&"vendor-noise"));
    assert!(!names.contains(&"embedded-vendor"));
    let raw = run(
        root.path(),
        cache.path(),
        &["events", "--json", "--include-artifacts", "--no-scan"],
    );
    assert!(
        raw.to_string().contains("embedded-vendor"),
        "raw indexed facts survive"
    );
    let sarif = run(
        root.path(),
        cache.path(),
        &["lint", "--deep", "--sarif", "--no-scan"],
    );
    let results = sarif["runs"][0]["results"].as_array().unwrap();
    let event_results: Vec<_> = results
        .iter()
        .filter(|r| r["ruleId"] == "ghost-event" || r["ruleId"] == "orphan-listener")
        .collect();
    assert_eq!(event_results.len(), ghosts.len() + orphans.len());
    assert!(
        event_results
            .iter()
            .all(|r| r["message"]["text"].as_str().unwrap().contains("indexed"))
    );
    assert!(
        event_results
            .iter()
            .all(|r| r["message"]["text"].as_str().unwrap().contains("REVIEW"))
    );
    assert!(!sarif.to_string().contains("emitted but not listened"));
}

#[test]
fn d33_html_physical_lines_and_same_line_provenance_agree() {
    let root = TempDir::new().expect("HTML fixture");
    let cache = TempDir::new().expect("private cache");
    let bundle = format!(
        "const padding = '{}'; emit('paired'); listen('paired', () => {{}}); listen('review-me', () => {{}});",
        "x".repeat(6000)
    );
    std::fs::write(root.path().join("page.html"), format!(
        "żółw🚀<script>emit('paired'); listen('paired', () => {{}}); emit('review-me');</script><script>{bundle}</script>\r\n<script\r\n type=\"module\"\r\n>emit('multiline');</script>"
    )).expect("physical HTML source");
    let summary = run(root.path(), cache.path(), &["pipelines", "--json"]);
    let items = summary["events"]["items"].as_array().expect("events");
    assert_eq!(items.len(), 3);
    let paired = items
        .iter()
        .find(|e| e["name"] == "paired")
        .expect("authored pair");
    assert_eq!(paired["status"], "ok");
    assert_eq!(paired["emitCount"], 1);
    assert_eq!(paired["listenCount"], 1);
    let ghosts = summary["events"]["ghostEmits"]
        .as_array()
        .expect("review gaps");
    assert_eq!(ghosts.len(), 2);
    assert!(
        ghosts
            .iter()
            .any(|g| g["name"] == "review-me" && g["line"] == 1 && g["action"] == "REVIEW")
    );
    assert!(
        ghosts
            .iter()
            .any(|g| g["name"] == "multiline" && g["line"] == 4)
    );
    assert_eq!(summary["events"]["excluded"]["vendored"], 3);
    for (include, expected_pairs) in [(false, 1), (true, 2)] {
        let mut args = vec!["events", "--json", "--no-scan"];
        if include {
            args.push("--include-artifacts");
        }
        let bridges = run(root.path(), cache.path(), &args);
        let bridges = bridges.as_array().expect("bridges");
        let paired = bridges
            .iter()
            .find(|e| e["name"] == "paired")
            .expect("pair retained");
        assert_eq!(
            paired["emits"].as_array().expect("emits").len(),
            expected_pairs
        );
        assert_eq!(
            paired["listens"].as_array().expect("listens").len(),
            expected_pairs
        );
        let review = bridges
            .iter()
            .find(|e| e["name"] == "review-me")
            .expect("review retained");
        assert_eq!(
            review["listens"].as_array().expect("listens").len(),
            usize::from(include)
        );
        for event in bridges {
            let expected = if event["name"] == "multiline" { 4 } else { 1 };
            for site in event["emits"]
                .as_array()
                .expect("emits")
                .iter()
                .chain(event["listens"].as_array().expect("listens"))
            {
                assert_eq!(site[1], expected, "{event}");
            }
        }
    }
    let sarif = run(
        root.path(),
        cache.path(),
        &["lint", "--deep", "--sarif", "--no-scan"],
    );
    let results = sarif["runs"][0]["results"]
        .as_array()
        .expect("SARIF results");
    let events: Vec<_> = results
        .iter()
        .filter(|r| r["ruleId"] == "ghost-event")
        .collect();
    assert_eq!(events.len(), 2);
    for event in events {
        let line = event["locations"][0]["physicalLocation"]["region"]["startLine"]
            .as_u64()
            .expect("line");
        let expected = if event["message"]["text"]
            .as_str()
            .expect("message")
            .contains("multiline")
        {
            4
        } else {
            1
        };
        assert_eq!(line, expected);
        assert_eq!(event["properties"]["action"], "REVIEW");
    }
}
