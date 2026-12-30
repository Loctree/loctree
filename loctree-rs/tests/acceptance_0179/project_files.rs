//! What a project keeps in `.loctree/`: settings apply, everything else is
//! ignored, and Loctree adds nothing.

use crate::support::*;
use serde_json::{Value, json};
use std::fs;
use std::path::Path;

const NOTE: &str = "NOTE-KEPT-IN-THE-PROJECT";

fn dead(lab: &Lab, root: &Path) -> Vec<String> {
    let found = lab.run(root, &["dead", "--json"]).json();
    let mut names: Vec<String> = found
        .as_array()
        .expect("a list")
        .iter()
        .map(|item| item["symbol"].as_str().expect("symbol").to_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn ignore_rules_and_suppressions_of_the_project_apply() {
    let lab = Lab::new();
    let root = lab.repo("project");
    fs::create_dir(root.join("extra")).unwrap();
    fs::write(root.join("extra/g.ts"), "export const made = 1;\n").unwrap();
    assert_eq!(dead(&lab, &root), ["deadOne", "made"]);

    fs::write(root.join(".loctignore"), "extra\n").unwrap();
    assert_eq!(dead(&lab, &root), ["deadOne"]);

    let ran = lab.run(&root, &["suppress", "dead_export", "deadOne"]);
    assert!(ran.ok(), "{}", ran.text());
    assert!(root.join(".loctree/suppressions.toml").is_file());
    assert_eq!(dead(&lab, &root), [""; 0]);
}

#[test]
fn unreadable_project_files_do_not_fail_a_scan() {
    let lab = Lab::new();
    let root = lab.repo("project");
    let local = root.join(".loctree");
    for (name, bytes) in [
        ("snapshot.json", &b"{ not json"[..]),
        ("snapshot.json", b"\xff\xfe\0"),
        ("snapshot-v15.db", b"not a database"),
        ("aicx-overlay.v1.json", b"{"),
        ("scan.lock", b"999999\n"),
        ("config.toml", b"[["),
        ("suppressions.toml", b"[["),
    ] {
        fs::create_dir_all(&local).unwrap();
        fs::write(local.join(name), bytes).unwrap();
        for args in [&["scan"][..], &["context", "--no-aicx"]] {
            let ran = lab.run(&root, args);
            assert!(ran.ok(), "{name}, {args:?}: {}", ran.text());
        }
        assert_eq!(lab.exports(&root), EXPORTS, "{name}");
        fs::remove_dir_all(&local).unwrap();
    }
    fs::write(&local, "a file, not a directory").unwrap();
    assert_eq!(lab.exports(&root), EXPORTS);
}

#[test]
fn structural_commands_leave_the_project_unchanged() {
    let lab = Lab::new();
    let root = lab.repo("project");
    let before = tree(&root);
    for args in [
        &["scan"][..],
        &["auto"],
        &["report"],
        &["context", "--no-aicx"],
        &["find", "deadOne"],
        &["dead"],
        &["findings"],
        &["diff", "--since", "HEAD"],
        &["doctor"],
    ] {
        lab.run(&root, args);
        assert_eq!(changed(&before, &root), [""; 0], "{args:?}");
    }
}

#[test]
fn context_leaves_the_project_unchanged() {
    let lab = Lab::new();
    let root = lab.repo("project");
    let before = tree(&root);
    let ran = lab.run(&root, &["context"]);
    assert!(ran.ok(), "{}", ran.text());
    assert_eq!(changed(&before, &root), [""; 0]);
}

/// A complete, current notes document. Only its location is wrong.
fn notes(repo_id: &str, commit: &str, catalog: &str) -> Value {
    json!({
        "schema": "loctree.overlay.intent.v1",
        "repo_id": repo_id,
        "snapshot_commit": commit,
        "anchor_catalog_revision": catalog,
        "store_revision": format!("sr1:{}", "0".repeat(64)),
        "overlay_revision": format!("ov1:{}", "0".repeat(64)),
        "producer_version": "1",
        "entries": [{
            "intent_id": "i1",
            "target": {"kind": "repo"},
            "thesis": NOTE,
            "status": "current",
            "authority": "operator_confirmed",
            "verification_status": "verified",
            "valid_from": "2026-01-01T00:00:00Z",
            "refs": [{"evidence_event_id": "e1", "ref": "session:one#1"}]
        }]
    })
}

fn assert_context_ignores(lab: &Lab, root: &Path, notes: &Value) {
    let local = root.join(".loctree");
    fs::create_dir_all(&local).unwrap();
    for args in [
        &["context", "--json"][..],
        &["context", "--full"],
        &["context"],
    ] {
        fs::write(local.join("aicx-overlay.v1.json"), notes.to_string()).unwrap();
        let ran = lab.run(root, args);
        assert!(ran.ok(), "{args:?}: {}", ran.text());
        assert!(
            !ran.out.contains(NOTE),
            "{args:?} used notes from the project"
        );
    }
}

#[test]
fn context_in_a_plain_directory_takes_notes_only_from_its_own_cache() {
    let lab = Lab::new();
    let root = lab.path("plain");
    write_sources(&root);
    let notes = notes("any/name", "0123456", &format!("acr1:{}", "0".repeat(64)));
    assert_context_ignores(&lab, &root, &notes);
}

#[test]
fn context_in_a_checkout_takes_notes_only_from_its_own_cache() {
    let lab = Lab::new();
    let root = lab.repo("project");
    let catalog = lab.run(&root, &["anchors", "--format", "json"]).json();
    let commit = git(&root, &["rev-parse", "--short=7", "HEAD"]);
    let notes = notes(
        catalog["repo_id"].as_str().expect("repo_id"),
        &commit,
        catalog["anchor_catalog_revision"]
            .as_str()
            .expect("revision"),
    );
    assert_context_ignores(&lab, &root, &notes);
}
