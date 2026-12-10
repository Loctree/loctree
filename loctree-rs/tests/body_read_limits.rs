//! Real CLI contract: line caps cannot bound a minified line; choosing a
//! character cap or full output is explicit, while cached analysis stays whole.
use assert_cmd::cargo::cargo_bin_cmd;

#[test]
fn monster_line_requires_explicit_output_choice_and_json_stays_clean() {
    let project = tempfile::tempdir().expect("project");
    let cache = tempfile::tempdir().expect("cache");
    let source = format!("pub const MONSTER: &str = \"{}\";", "ą".repeat(524_288));
    std::fs::write(project.path().join("monster.rs"), &source).expect("source");
    let run = |options: &[&str]| {
        let mut cmd = cargo_bin_cmd!("loct");
        cmd.current_dir(project.path())
            .env("LOCT_CACHE_DIR", cache.path())
            .env("LOCT_OPEN_BROWSER", "0")
            .env(loctree::snapshot::LOCT_ALLOW_NON_GIT_ROOT_ENV, "1")
            .args(["body", "monster.rs:1-1", "--json"])
            .args(options);
        cmd.output().expect("run loct")
    };

    let refused = run(&["--max-lines", "1"]);
    assert!(!refused.status.success());
    assert!(
        refused.stdout.is_empty(),
        "warning must not pollute JSON stdout"
    );
    let warning = String::from_utf8_lossy(&refused.stderr);
    assert!(warning.contains("Monster source line"), "{warning}");
    assert!(warning.contains("--max-chars"), "{warning}");
    assert!(warning.contains("--no-limit"), "{warning}");

    let limited = run(&["--max-chars", "40"]);
    assert!(
        limited.status.success(),
        "{}",
        String::from_utf8_lossy(&limited.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&limited.stdout).expect("clean JSON");
    assert_eq!(json["source"].as_str().expect("source").chars().count(), 40);
    assert_eq!(json["read_limit"]["total_chars"], source.chars().count());
    assert_eq!(json["read_limit"]["returned_chars"], 40);
    assert_eq!(json["truncated"], true);
    assert!(String::from_utf8_lossy(&limited.stderr).contains("Explicit --max-chars"));

    let full = run(&["--no-limit"]);
    assert!(
        full.status.success(),
        "{}",
        String::from_utf8_lossy(&full.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&full.stdout).expect("full JSON");
    assert_eq!(json["source"], source);
    assert_eq!(json["truncated"], false);
    assert!(json.get("read_limit").is_none());
}

#[test]
fn ordinary_body_has_no_implicit_line_cap() {
    let project = tempfile::tempdir().expect("project");
    let cache = tempfile::tempdir().expect("cache");
    let source = format!("pub fn complete() {{\n{}}}", "    let _ = 1;\n".repeat(250));
    std::fs::write(project.path().join("long.rs"), &source).expect("source");
    for (options, truncated) in [(&[][..], false), (&["--max-lines", "4"][..], true)] {
        let output = cargo_bin_cmd!("loct")
            .current_dir(project.path())
            .env("LOCT_CACHE_DIR", cache.path())
            .env("LOCT_OPEN_BROWSER", "0")
            .env(loctree::snapshot::LOCT_ALLOW_NON_GIT_ROOT_ENV, "1")
            .args(["body", "complete", "--json"])
            .args(options)
            .output()
            .expect("run loct");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let json: serde_json::Value = serde_json::from_slice(&output.stdout).expect("JSON");
        let body = &json["bodies"][0];
        assert_eq!(body["truncated"], truncated);
        if truncated {
            assert_eq!(body["line_cap"], 4);
        } else {
            assert!(body["line_cap"].is_null());
            assert_eq!(body["source"], source);
        }
    }
}
