//! A project without a remote cannot safely search cross-session memory.
use assert_cmd::cargo::cargo_bin_cmd;
use serde_json::Value;

fn track_source(root: &std::path::Path) {
    let repo = git2::Repository::init(root).unwrap();
    let mut index = repo.index().unwrap();
    index.add_path(std::path::Path::new("catalog.rs")).unwrap();
    if root.join("src/active.rs").is_file() {
        index
            .add_path(std::path::Path::new("src/active.rs"))
            .unwrap();
    }
    index.write().unwrap();
    let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
    let sig = git2::Signature::now("Fixture", "fixture@example.invalid").unwrap();
    repo.commit(Some("HEAD"), &sig, &sig, "catalog fixture", &tree, &[])
        .unwrap();
}

#[test]
fn discovery_preserves_local_results_and_reports_missing_memory_scope() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(
        root.path().join("catalog.rs"),
        "pub fn classify_readiness() {}\n",
    )
    .unwrap();
    track_source(root.path());
    let cache = tempfile::tempdir().unwrap();
    for query in ["classify_readiness", "dlaczego katalog żąda przebudowy"] {
        let run = |enrich: bool| {
            let mut cmd = cargo_bin_cmd!("loct");
            cmd.env("LOCT_CACHE_DIR", cache.path())
                .current_dir(root.path())
                .args(["find", "--discover", query, "--json"]);
            if enrich {
                cmd.arg("--with-aicx");
            }
            let result = cmd.assert().success();
            serde_json::from_slice::<Value>(&result.get_output().stdout).unwrap()
        };
        let plain = run(false);
        let mut enriched = run(true);
        let memory = enriched
            .as_object_mut()
            .unwrap()
            .remove("aicx_status")
            .unwrap();
        assert_eq!(memory["ok"], false);
        assert_eq!(memory["error_kind"], "ambiguous_project");
        assert_eq!(plain, enriched);
    }
}

#[test]
fn find_and_diff_advertise_history_scope() {
    for command in ["find", "diff"] {
        let help = cargo_bin_cmd!("loct")
            .args([command, "--help"])
            .assert()
            .success();
        let stdout = String::from_utf8_lossy(&help.get_output().stdout);
        assert!(stdout.contains("--with-aicx"), "{command}");
        assert!(stdout.contains("--aicx-project"), "{command}");
    }
}

#[cfg(unix)]
#[test]
fn only_scoped_supported_passages_become_decisions_across_find_modes() {
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("project");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("catalog.rs"), "pub fn classify_readiness() {}\n").unwrap();
    std::fs::create_dir(root.join("src")).unwrap();
    std::fs::write(root.join("src/active.rs"), "pub fn active() {}\n").unwrap();

    track_source(&root);
    let mut items = Vec::new();
    for (id, project, disposition, source, passage) in [
        (
            "direct",
            "fixture/catalog",
            "supported",
            "matched_passage",
            "classify_readiness and Vanished::Symbol previously lived in src/retired.rs.",
        ),
        (
            "lexical",
            "fixture/catalog",
            "supported",
            "lexical_context",
            "classify_readiness",
        ),
        (
            "weak",
            "fixture/catalog",
            "weak_candidate",
            "matched_passage",
            "classify_readiness",
        ),
        (
            "legacy",
            "fixture/catalog",
            "supported",
            "legacy_session_preview",
            "classify_readiness",
        ),
        (
            "blank",
            "fixture/catalog",
            "supported",
            "matched_passage",
            " ",
        ),
        (
            "meta",
            "fixture/catalog",
            "meta",
            "matched_passage",
            "classify_readiness",
        ),
        (
            "unknown",
            "fixture/catalog",
            "supported",
            "future_provenance",
            "classify_readiness",
        ),
        (
            "foreign",
            "other/catalog",
            "supported",
            "matched_passage",
            "classify_readiness",
        ),
    ] {
        items.push(
            json!({"session_id":id,"project":project,"agent":"codex","score":85,
            "date":"2026-11-20","excerpt_source":source,"candidate_disposition":disposition,
            "path":"/private/session/extract","matches":[passage]}),
        );
    }
    let fixture = dir.path().join("response.json");
    std::fs::write(
        &fixture,
        json!({"results":items.len(),"scanned":9,"items":items}).to_string(),
    )
    .unwrap();
    let executable = dir.path().join("aicx");
    std::fs::write(&executable, "#!/bin/sh\ncat \"$TEST_SEARCH_RESPONSE\"\n").unwrap();
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
    for mode in ["--discover", "--literal", "--regex"] {
        let result = cargo_bin_cmd!("loct")
            .current_dir(&root)
            .env("LOCT_CACHE_DIR", dir.path().join("cache"))
            .env("LOCT_AICX_MODE", "cli")
            .env("LOCT_AICX_BINARY", &executable)
            .env("TEST_SEARCH_RESPONSE", &fixture)
            .args([
                "find",
                mode,
                "classify_readiness",
                "--with-aicx",
                "--aicx-project",
                "fixture/catalog",
                "--json",
            ])
            .assert()
            .success();
        let value: Value = serde_json::from_slice(&result.get_output().stdout).unwrap();
        let memory = &value["aicx_memory"];
        let accepted = memory["accepted_decisions"].as_array().expect(mode);
        let mut ids: Vec<_> = accepted
            .iter()
            .map(|v| v["session_id"].as_str().unwrap())
            .collect();
        ids.sort();
        assert_eq!(ids, ["direct", "lexical"], "{mode}");
        assert!(accepted.iter().all(|v| v["commit_link"].is_null()));
        assert_eq!(memory["suppressed_candidates"].as_array().unwrap().len(), 6);
        let claims = &memory["impact_claims"];
        assert!(
            claims["drifted_targets"]
                .to_string()
                .contains("src/retired.rs")
        );
        assert!(!claims["file_impact"].to_string().contains("src/retired.rs"));
        assert!(
            claims["drifted_targets"]
                .to_string()
                .contains("Vanished::Symbol")
        );
        assert!(
            !claims["file_impact"]
                .to_string()
                .contains("Vanished::Symbol")
        );
        assert!(
            claims["decision_memory"]
                .as_array()
                .unwrap()
                .iter()
                .all(|d| d["authority"] == "semantic_guess")
        );
        assert!(
            claims["symbol_uses"].is_array()
                && claims["file_impact"].is_array()
                && claims["tests"].is_array()
        );
        assert!(
            !memory["impact_claims"]
                .to_string()
                .contains("/private/session/extract")
        );
    }
}

#[test]
fn empty_results_keep_retrieval_scope_and_completeness() {
    use loctree::aicx::AicxSearchOutcome;
    use serde_json::json;
    let input = json!({"results":0, "scanned":9, "items":[],
        "oracle_status":{"retrieval":{"executed_path":"hybrid_fusion","completeness":"partial"}},
        "index_snapshot":{"verification_scope":"admitted_catalog"}});
    for transport in ["cli", "mcp"] {
        let AicxSearchOutcome::Success {
            items,
            oracle_status,
            index_snapshot,
            ..
        } = AicxSearchOutcome::from_json(input.clone(), transport)
        else {
            panic!("empty {transport} success envelope rejected")
        };
        assert!(items.is_empty());
        let oracle = serde_json::to_value(oracle_status).unwrap();
        assert_eq!(oracle["retrieval"]["executed_path"], "hybrid_fusion");
        assert_eq!(oracle["retrieval"]["completeness"], "partial");
        assert_eq!(
            serde_json::to_value(index_snapshot).unwrap()["verification_scope"],
            "admitted_catalog"
        );
    }
}

#[test]
fn domain_errors_survive_both_envelope_shapes() {
    use loctree::aicx::AicxSearchOutcome;
    use serde_json::json;
    let data = json!({"error_kind":"ambiguous_project","requested_project":"catalog",
        "candidates":["a/catalog","b/catalog"],"message":"Choose a project"});
    for (transport, envelope) in [
        ("cli", data.clone()),
        ("mcp", json!({"error":{"data":data}})),
    ] {
        let AicxSearchOutcome::AmbiguousProject { candidates, .. } =
            AicxSearchOutcome::from_json(envelope, transport)
        else {
            panic!("{transport} lost the ambiguity error")
        };
        assert_eq!(candidates, ["a/catalog", "b/catalog"]);
    }
}

#[test]
fn metadata_only_fails_closed_before_reading_private_fields() {
    use loctree::aicx::{AicxClient, SearchProjection, memory_link::MemoryLink};
    use loctree::snapshot::Snapshot;
    use std::sync::Arc;
    let root = tempfile::tempdir().unwrap();
    let snapshot = Snapshot::new(vec![root.path().display().to_string()]);
    let resolver = MemoryLink::new(Arc::new(AicxClient::new("fixture/catalog")), None)
        .with_projection(SearchProjection::MetadataOnly);
    let error = resolver
        .resolve_for_find("private-question", Some("/Users/private"), &[], &snapshot)
        .unwrap_err();
    let exposed = serde_json::to_string(&error).unwrap();
    assert!(!exposed.contains("private-question") && !exposed.contains("/Users/"));
}

#[test]
fn typed_refusals_and_timeouts_are_distinct_from_empty_results() {
    use loctree::aicx::{AicxSearchOutcome, memory_link::MemoryLinkError};
    use serde_json::json;
    let missing = json!({"error_kind":"project_not_found","requested_project":"x/y","message":"Unknown project"});
    let unavailable = json!({"error_kind":"semantic_search_unavailable","cause":"no_index","message":"Build an index"});
    for transport in ["cli", "mcp"] {
        assert!(matches!(
            AicxSearchOutcome::from_json(missing.clone(), transport),
            AicxSearchOutcome::ProjectNotFound { .. }
        ));
        assert!(matches!(
            AicxSearchOutcome::from_json(unavailable.clone(), transport),
            AicxSearchOutcome::SemanticSearchUnavailable { .. }
        ));
    }
    let error = MemoryLinkError::TimedOut {
        timeout: std::time::Duration::from_secs(1),
    };
    assert_eq!(
        loctree::analyzer::search::aicx_memory_error(&error)["error_kind"],
        "timed_out"
    );
}

#[test]
fn git_body_edit_is_one_zero_context_hunk() {
    use std::process::Command;
    let root = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let result = Command::new("git")
            .current_dir(root.path())
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
    };
    git(&["init", "-q"]);
    let source =
        "pub fn classify_readiness(schema: bool, drift: bool) -> bool {\n    schema && drift\n}\n";
    std::fs::write(root.path().join("catalog.rs"), source).unwrap();
    git(&["add", "catalog.rs"]);
    git(&["commit", "-qm", "base"]);
    std::fs::write(
        root.path().join("catalog.rs"),
        source.replace("schema && drift", "schema || drift"),
    )
    .unwrap();
    git(&["commit", "-qam", "target"]);
    let repo = loctree::git::GitRepo::discover(root.path()).unwrap();
    let hunks = repo.changed_hunks("HEAD~1", Some("HEAD")).unwrap();
    assert_eq!(hunks.len(), 1);
    let h = &hunks[0];
    assert_eq!(
        (h.old_start, h.old_lines, h.new_start, h.new_lines),
        (2, 1, 2, 1)
    );
}

#[test]
fn parses_current_evidence_rows_without_promoting_legacy_provenance() {
    use loctree::aicx::AicxSearchOutcome;
    use serde_json::json;
    let row = json!({
        "session_id": "session-1", "date": "2026-12-05", "agent": "codex",
        "project": "fixture/catalog", "path": "/private/source.md",
        "matches": ["cursorUpdate"], "base_score": 30, "evidence_score": 0
    });
    let packet = json!({
        "items": [row], "results": 1, "oracle_status": {"scanned_count": 8},
        "index_snapshot": {"freshness_verified": true}
    });
    for envelope in [packet.clone(), packet["items"].clone()] {
        let AicxSearchOutcome::Success { items, results, .. } =
            AicxSearchOutcome::from_json(envelope, "cli")
        else {
            panic!("evidence packet was rejected");
        };
        assert_eq!(results, 1);
        assert_eq!(items[0].score, 30);
        assert_eq!(items[0].matches, ["cursorUpdate"]);
        assert!(items[0].candidate_disposition.is_none());
    }
}

#[cfg(unix)]
#[test]
fn cli_find_retains_results_when_history_is_unavailable() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().expect("fixture root");
    let cache = tempfile::tempdir().expect("fixture cache");
    std::fs::write(
        root.path().join("catalog.rs"),
        "pub fn cursor_target() {}\n",
    )
    .expect("fixture source");
    track_source(root.path());
    let fake = cache.path().join("fake-aicx");
    for (script, expected) in [
        ("#!/bin/sh\nprintf '%s' broken", "unavailable"),
        ("#!/bin/sh\nexec /bin/sleep 5", "timed_out"),
    ] {
        std::fs::write(&fake, script).expect("fake AICX script");
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755))
            .expect("executable");
        let result = cargo_bin_cmd!("loct")
            .current_dir(root.path())
            .env("LOCT_CACHE_DIR", cache.path())
            .env("LOCT_AICX_MODE", "cli")
            .env("LOCT_AICX_BINARY", &fake)
            .env("LOCT_AICX_TIMEOUT_SECS", "1")
            .args([
                "find",
                "cursor_target",
                "--aicx-project",
                "fixture/catalog",
                "--with-aicx",
                "--json",
            ])
            .assert()
            .success();
        let data: Value = serde_json::from_slice(&result.get_output().stdout).expect("find JSON");
        assert_eq!(data["matches"]["total"], 1);
        assert_eq!(data["aicx_status"]["ok"], false);
        assert_eq!(data["aicx_status"]["error_kind"], expected);
        assert!(data["aicx_status"]["error"].is_string());
    }
}
