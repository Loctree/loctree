//! Integration tests for:
//! - Cut A: Declarative `.loctree/policy.toml` graph rules in `loct lint`
//!   (`forbid_import`, `forbid_reach`/`forbid_call`, `max_fan_in`, `--policy`,
//!   `--json`, `--sarif`, `--fail` exit code semantics, JS/TS + Swift cross-file).
//! - Cut B: Safe cleanup of stale in-tree `.loctree/context-atlas` via
//!   `loct doctor --fix --yes` and `loct context --clean-legacy-atlas`.

use assert_cmd::cargo::cargo_bin_cmd;
use git2::{Repository, Signature};
use serde_json::Value;
use std::path::Path;
use std::thread::sleep;
use std::time::Duration;
use tempfile::TempDir;

fn git_fixture(files: &[(&str, &str)]) -> (TempDir, TempDir) {
    let root = TempDir::new().expect("root");
    let cache = TempDir::new().expect("cache");
    let repo = Repository::init(root.path()).expect("git init");
    let mut index = repo.index().expect("index");
    for (rel, body) in files {
        let path = root.path().join(rel);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(&path, body).expect("write fixture file");
        index.add_path(Path::new(rel)).expect("stage fixture file");
    }
    index.write().expect("write index");
    let tree = repo
        .find_tree(index.write_tree().expect("tree id"))
        .expect("tree");
    let signature = Signature::now("Fixture", "fixture@example.invalid").expect("signature");
    repo.commit(Some("HEAD"), &signature, &signature, "fixture", &tree, &[])
        .expect("commit");
    (root, cache)
}

fn loct(cwd: &Path, cache: &Path) -> assert_cmd::Command {
    let mut cmd = cargo_bin_cmd!("loct");
    cmd.current_dir(cwd)
        .env("HOME", cache)
        .env("LOCT_AICX_BINARY", "/usr/bin/false")
        .env("AICX_MCP_BINARY", "/usr/bin/false")
        .env("LOCT_CACHE_DIR", cache)
        .env("LOCT_NO_GITIGNORE", "1")
        .env("LOCT_OPEN_BROWSER", "0");
    cmd
}

fn scan(root: &Path, cache: &Path) {
    loct(root, cache).arg("scan").assert().success();
}

#[test]
fn policy_lint_cross_file_reach_import_fan_in_json_sarif_and_fail_codes() {
    let policy_toml = r#"
[[forbid_import]]
id = "ui-must-not-import-db"
from_glob = "src/views/**"
to_glob = "src/db/**"
severity = "error"
message = "Views must not import DB layer directly"

[[forbid_reach]]
id = "profile-view-no-blocking-sync"
from_glob = "src/views/**"
from_symbol = "ProfileView"
target_symbol = "forbiddenSyncCall"
max_depth = 3
severity = "error"

[[max_fan_in]]
id = "shared-fan-in-cap"
glob = "src/core/**"
limit = 2
severity = "warning"
"#;

    let (root, cache) = git_fixture(&[
        (".loctree/policy.toml", policy_toml),
        (
            "src/db/blocking.ts",
            "export function forbiddenSyncCall(): string {\n  return 'blocked';\n}\n",
        ),
        (
            "src/services/helper.ts",
            "import { forbiddenSyncCall } from '../db/blocking';\n\
             import { sharedUtil } from '../core/shared';\n\
             export function fetchProfile(): string {\n\
               sharedUtil();\n\
               return forbiddenSyncCall();\n\
             }\n",
        ),
        (
            "src/views/ProfileView.ts",
            "import { fetchProfile } from '../services/helper';\n\
             import { sharedUtil } from '../core/shared';\n\
             export function ProfileView(): string {\n\
               sharedUtil();\n\
               return fetchProfile();\n\
             }\n",
        ),
        (
            "src/views/LegacyWidget.ts",
            "import { forbiddenSyncCall } from '../db/blocking';\n\
             import { sharedUtil } from '../core/shared';\n\
             export function LegacyWidget(): string {\n\
               sharedUtil();\n\
               return forbiddenSyncCall();\n\
             }\n",
        ),
        (
            "src/core/shared.ts",
            "export function sharedUtil(): number {\n  return 42;\n}\n",
        ),
    ]);

    scan(root.path(), cache.path());

    // 1. `loct lint --fail` must exit 1 because of `error`-severity violations.
    let fail_out = loct(root.path(), cache.path())
        .args(["lint", "--fail"])
        .output()
        .expect("lint --fail");
    assert_eq!(
        fail_out.status.code(),
        Some(1),
        "expected exit 1 on error policy violations.\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&fail_out.stdout),
        String::from_utf8_lossy(&fail_out.stderr)
    );
    let fail_stdout = String::from_utf8_lossy(&fail_out.stdout);
    assert!(
        fail_stdout.contains("profile-view-no-blocking-sync"),
        "human output must list forbid_reach rule:\n{fail_stdout}"
    );
    assert!(
        fail_stdout.contains("ui-must-not-import-db"),
        "human output must list forbid_import rule:\n{fail_stdout}"
    );

    // 2. `loct lint --json` emits structured JSON with violations and summary.
    let json_out = loct(root.path(), cache.path())
        .args(["lint", "--json"])
        .output()
        .expect("lint --json");
    assert!(
        json_out.status.success(),
        "lint --json without --fail must exit 0: {}",
        String::from_utf8_lossy(&json_out.stderr)
    );
    let json: Value = serde_json::from_slice(&json_out.stdout).expect("valid lint JSON");
    assert_eq!(json["rules_evaluated"], 3);
    let violations = json["violations"].as_array().expect("violations array");

    let reach_v = violations
        .iter()
        .find(|v| v["rule_id"] == "profile-view-no-blocking-sync")
        .expect("forbid_reach violation in JSON");
    assert_eq!(reach_v["kind"], "forbid_reach");
    assert_eq!(reach_v["severity"], "error");
    assert_eq!(reach_v["file"], "src/views/ProfileView.ts");
    assert_eq!(reach_v["target_file"], "src/db/blocking.ts");
    assert_eq!(reach_v["target_symbol"], "forbiddenSyncCall");
    assert_eq!(reach_v["depth"], 2);
    let path_arr: Vec<&str> = reach_v["path"]
        .as_array()
        .expect("path array")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(
        path_arr,
        vec![
            "src/views/ProfileView.ts::ProfileView",
            "src/services/helper.ts::fetchProfile",
            "src/db/blocking.ts::forbiddenSyncCall",
        ]
    );

    let import_v = violations
        .iter()
        .find(|v| v["rule_id"] == "ui-must-not-import-db")
        .expect("forbid_import violation in JSON");
    assert_eq!(import_v["kind"], "forbid_import");
    assert_eq!(import_v["file"], "src/views/LegacyWidget.ts");
    assert_eq!(import_v["target_file"], "src/db/blocking.ts");

    let fan_in_v = violations
        .iter()
        .find(|v| v["rule_id"] == "shared-fan-in-cap")
        .expect("max_fan_in violation in JSON");
    assert_eq!(fan_in_v["severity"], "warning");
    assert_eq!(fan_in_v["fan_in"], 3);
    assert_eq!(fan_in_v["limit"], 2);

    // 3. `loct lint --sarif --fail` emits SARIF 2.1.0 with policy results and exits 1.
    let sarif_out = loct(root.path(), cache.path())
        .args(["lint", "--sarif", "--fail"])
        .output()
        .expect("lint --sarif --fail");
    assert_eq!(sarif_out.status.code(), Some(1));
    let sarif: Value = serde_json::from_slice(&sarif_out.stdout).expect("valid SARIF JSON");
    assert_eq!(sarif["version"], "2.1.0");
    let sarif_results = sarif["runs"][0]["results"]
        .as_array()
        .expect("SARIF results");
    assert!(
        sarif_results
            .iter()
            .any(|r| { r["ruleId"] == "profile-view-no-blocking-sync" && r["level"] == "error" }),
        "SARIF must include error-level forbid_reach result: {sarif}"
    );
    assert!(
        sarif_results
            .iter()
            .any(|r| r["ruleId"] == "ui-must-not-import-db" && r["level"] == "error"),
        "SARIF must include error-level forbid_import result: {sarif}"
    );
    assert!(
        sarif_results
            .iter()
            .any(|r| r["ruleId"] == "shared-fan-in-cap" && r["level"] == "warning"),
        "SARIF must include warning-level max_fan_in result: {sarif}"
    );
    let sarif_rules = sarif["runs"][0]["tool"]["driver"]["rules"]
        .as_array()
        .expect("SARIF driver rules");
    assert!(
        sarif_rules
            .iter()
            .any(|r| r["id"] == "profile-view-no-blocking-sync")
    );

    // 4. Warning-only policy with `--policy` + `--fail` must exit 0 while still reporting warning.
    let warn_policy_path = root.path().join("warn-only-policy.toml");
    std::fs::write(
        &warn_policy_path,
        r#"
[[forbid_call]]
id = "warn-only-call"
from_glob = "src/views/**"
target_symbol = "forbiddenSyncCall"
severity = "warning"
"#,
    )
    .expect("write warn policy");
    let warn_out = loct(root.path(), cache.path())
        .args([
            "lint",
            "--policy",
            warn_policy_path.to_str().expect("utf8 path"),
            "--fail",
            "--json",
        ])
        .output()
        .expect("lint --policy warn-only --fail");
    assert_eq!(
        warn_out.status.code(),
        Some(0),
        "warning-only policy must exit 0 under --fail.\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&warn_out.stdout),
        String::from_utf8_lossy(&warn_out.stderr)
    );
    let warn_json: Value = serde_json::from_slice(&warn_out.stdout).expect("warn JSON");
    assert_eq!(warn_json["summary"]["errors"], 0);
    assert!(
        warn_json["summary"]["warnings"].as_u64().unwrap_or(0) >= 1,
        "warning count must be >= 1: {warn_json}"
    );

    // 5. Missing explicit `--policy` must fail cleanly with exit 2.
    let missing_out = loct(root.path(), cache.path())
        .args(["lint", "--policy", "does-not-exist.toml"])
        .output()
        .expect("lint missing policy");
    assert_eq!(missing_out.status.code(), Some(2));
}

#[test]
fn policy_lint_swift_cross_file_struct_body_reaches_forbidden_symbol() {
    let policy_toml = r#"
[[forbid_reach]]
id = "swift-view-no-blocking-read"
from_glob = "Sources/App/ProfileView.swift"
from_symbol = "ProfileView"
target_symbol = "blockingSyncRead"
max_depth = 3
severity = "error"
"#;

    let (root, cache) = git_fixture(&[
        (".loctree/policy.toml", policy_toml),
        (
            "Sources/App/BlockingStore.swift",
            "func blockingSyncRead() -> String {\n    return \"disk\"\n}\n",
        ),
        (
            "Sources/App/Helper.swift",
            "func renderHelper() -> String {\n    return blockingSyncRead()\n}\n",
        ),
        (
            "Sources/App/ProfileView.swift",
            "struct ProfileView {\n    var body: String {\n        return renderHelper()\n    }\n}\n",
        ),
    ]);

    scan(root.path(), cache.path());

    let out = loct(root.path(), cache.path())
        .args(["lint", "--fail", "--json"])
        .output()
        .expect("swift lint --fail --json");
    assert_eq!(
        out.status.code(),
        Some(1),
        "Swift cross-file struct->body->helper->forbidden reach must fail.\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let json: Value = serde_json::from_slice(&out.stdout).expect("swift lint JSON");
    let violations = json["violations"].as_array().expect("violations");
    let v = violations
        .iter()
        .find(|v| v["rule_id"] == "swift-view-no-blocking-read")
        .expect("swift-view-no-blocking-read violation");
    assert_eq!(v["file"], "Sources/App/ProfileView.swift");
    assert_eq!(v["target_file"], "Sources/App/BlockingStore.swift");
    assert_eq!(v["target_symbol"], "blockingSyncRead");
}

#[test]
fn legacy_atlas_cleanup_doctor_fix_and_context_flag_preserve_user_files() {
    let (root, cache) = git_fixture(&[
        ("src/a.ts", "export const a = 1;\n"),
        (
            ".loctree/policy.toml",
            "[[forbid_import]]\nfrom_glob = \"src/ui/**\"\nto_glob = \"src/db/**\"\n",
        ),
    ]);

    // Populate stale in-tree `.loctree/context-atlas` first, then sleep briefly
    // and run `scan` + `context` so the central cache atlas is strictly newer.
    let legacy_dir = root.path().join(".loctree/context-atlas");
    let legacy_run = legacy_dir.join("runs/project");
    std::fs::create_dir_all(&legacy_run).expect("create legacy runs/project");
    std::fs::write(legacy_dir.join("manifest.md"), "# legacy\n").expect("manifest.md");
    std::fs::write(
        legacy_dir.join("manifest.json"),
        r#"{"protocol":"loctree.context_atlas.v1","status":"atlas_ready","project":"p","snapshot":"s","generated_at":"t","atlas_dir":".loctree/context-atlas","manifest":"manifest.md","manifest_json":"manifest.json","recommended_start":"00-core-map.md","cards":[{"id":"00","title":"Core","path":"00-core-map.md","lines":1,"bytes":1,"why":"w","saves_you_from":"s"}],"message":"m"}"#,
    )
    .expect("manifest.json");
    std::fs::write(legacy_dir.join("00-core-map.md"), "core\n").expect("00-core-map.md");
    std::fs::write(legacy_dir.join("01-structural-map.md"), "struct\n")
        .expect("01-structural-map.md");
    std::fs::write(legacy_dir.join("01-structural-map.full.json"), "{}\n")
        .expect("01-structural-map.full.json");
    std::fs::write(legacy_run.join("00-core-map.md"), "run core\n")
        .expect("runs/project/00-core-map.md");
    // User-created non-Loctree file that MUST survive cleanup.
    let user_note = legacy_dir.join("user-notes.md");
    std::fs::write(&user_note, "keep me\n").expect("write user notes");

    sleep(Duration::from_millis(25));
    scan(root.path(), cache.path());
    loct(root.path(), cache.path())
        .args(["context", "--json"])
        .assert()
        .success();

    // `loct doctor --json` must warn about the stale in-tree atlas.
    let doc_before = loct(root.path(), cache.path())
        .args(["doctor", "--json"])
        .output()
        .expect("doctor before");
    let doc_before_json: Value =
        serde_json::from_slice(&doc_before.stdout).expect("doctor before JSON");
    assert!(
        doc_before_json["warnings"]
            .as_array()
            .expect("warnings")
            .iter()
            .filter_map(Value::as_str)
            .any(|w| w.starts_with("stale in-tree context atlas at ")),
        "expected stale atlas warning before cleanup: {doc_before_json}"
    );

    // `loct doctor --fix --yes --json` cleans Loctree files and preserves `user-notes.md` & `policy.toml`.
    let doc_fix = loct(root.path(), cache.path())
        .args(["doctor", "--fix", "--yes", "--json"])
        .output()
        .expect("doctor --fix --yes");
    assert!(
        doc_fix.status.success(),
        "doctor --fix --yes failed: {}",
        String::from_utf8_lossy(&doc_fix.stderr)
    );
    assert!(!legacy_dir.join("manifest.md").exists());
    assert!(!legacy_dir.join("manifest.json").exists());
    assert!(!legacy_dir.join("00-core-map.md").exists());
    assert!(!legacy_dir.join("01-structural-map.full.json").exists());
    assert!(!legacy_run.exists(), "empty runs/project must be removed");
    assert!(
        user_note.exists(),
        "non-Loctree user-notes.md must be preserved"
    );
    assert!(
        root.path().join(".loctree/policy.toml").exists(),
        ".loctree/policy.toml must be preserved"
    );

    // Now remove `user-notes.md`, put back a stale Loctree card, and test `loct context --clean-legacy-atlas`.
    std::fs::remove_file(&user_note).expect("remove user note");
    std::fs::write(legacy_dir.join("00-core-map.md"), "stale again\n").expect("stale card");

    // Touch active cache atlas or wait briefly so active stays newer.
    sleep(Duration::from_millis(25));
    let ctx_clean = loct(root.path(), cache.path())
        .args(["context", "--clean-legacy-atlas", "--json"])
        .output()
        .expect("context --clean-legacy-atlas");
    assert!(
        ctx_clean.status.success(),
        "context --clean-legacy-atlas failed: {}",
        String::from_utf8_lossy(&ctx_clean.stderr)
    );
    assert!(
        !legacy_dir.exists(),
        "empty .loctree/context-atlas dir must be removed after cleaning all Loctree files"
    );
    assert!(
        root.path().join(".loctree/policy.toml").exists(),
        ".loctree/policy.toml must remain intact"
    );

    // Doctor must now report ZERO warnings.
    let doc_after = loct(root.path(), cache.path())
        .args(["doctor", "--json"])
        .output()
        .expect("doctor after");
    let doc_after_json: Value =
        serde_json::from_slice(&doc_after.stdout).expect("doctor after JSON");
    assert!(
        doc_after_json["warnings"]
            .as_array()
            .is_none_or(|arr| arr.is_empty()),
        "warnings must be empty after full cleanup: {doc_after_json}"
    );

    // Safety guard: if `.loctree/context-atlas` is NEWER than active cache atlas,
    // `loct doctor --fix --yes` must NOT delete it.
    sleep(Duration::from_millis(25));
    std::fs::create_dir_all(&legacy_dir).expect("recreate newer legacy dir");
    let newer_card = legacy_dir.join("00-core-map.md");
    std::fs::write(&newer_card, "newer than cache\n").expect("write newer card");
    let doc_newer = loct(root.path(), cache.path())
        .args(["doctor", "--fix", "--yes", "--json"])
        .output()
        .expect("doctor --fix --yes with newer in-tree dir");
    assert!(doc_newer.status.success());
    assert!(
        newer_card.exists(),
        "newer in-tree atlas must NOT be removed by doctor --fix"
    );
}
