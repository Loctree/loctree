//! All twelve tools declare and keep the read-only promise.

use std::fs;

use serde_json::{Value, json};

use crate::support::{Client, MANIFEST, Repo};

fn calls() -> [(&'static str, Value); 13] {
    [
        ("context", json!({})),
        ("repo-view", json!({})),
        ("slice", json!({"file": "src/lib.rs"})),
        ("body", json!({"symbol": "read_probe"})),
        ("find", json!({"name": "read_probe"})),
        // Large enough to be stored as a payload file.
        (
            "find",
            json!({"name": "bulk", "mode": "regex", "full": true, "limit": 5000}),
        ),
        ("impact", json!({"file": "src/lib.rs"})),
        ("diff", json!({"since": "HEAD"})),
        ("tree", json!({})),
        ("focus", json!({"directory": "src"})),
        ("follow", json!({"scope": "all"})),
        ("suppressions", json!({})),
        ("prism", json!({"task": ["read_probe", "bulk"]})),
    ]
}

fn repo() -> Repo {
    let mut bulk = String::new();
    for index in 0..1500 {
        bulk.push_str(&format!(
            "pub const BULK_{index}: &str = \"bulk {index}\";\n"
        ));
    }
    let repo = Repo::tracked(&[
        MANIFEST,
        ("src/lib.rs", "pub mod bulk;\npub fn read_probe() {}\n"),
        ("src/bulk.rs", &bulk),
    ]);
    repo.git(&["commit", "-q", "-m", "fixture"]);
    repo
}

fn assert_nothing_changes(repo: &Repo, client: &mut Client) {
    let before = repo.state();
    let mut stored_payload = false;
    for (tool, arguments) in calls() {
        let raw = client.call(tool, arguments);
        stored_payload |= raw.contains("full_payload");
        let after = repo.state();
        let changed: Vec<_> = before
            .keys()
            .chain(after.keys())
            .filter(|path| before.get(*path) != after.get(*path))
            .collect();
        assert!(changed.is_empty(), "{tool} changed {changed:?}");
    }
    assert!(stored_payload, "one answer must exercise payload storage");
}

#[test]
fn every_tool_declares_read_only_hint() {
    let repo = repo();
    let mut client = repo.client();
    let id = client.send("tools/list", json!({}));
    let answer = client.answer(id);
    let tools = answer["result"]["tools"].as_array().expect("tools");
    assert_eq!(tools.len(), 12);
    for tool in tools {
        assert_eq!(
            tool["annotations"]["readOnlyHint"], true,
            "{}",
            tool["name"]
        );
    }
}

#[test]
fn no_tool_changes_a_file_in_a_clean_checkout() {
    let repo = repo();
    assert_nothing_changes(&repo, &mut repo.client());
}

/// Payload files of an old server must survive a stored answer.
#[test]
fn no_tool_removes_old_payload_files() {
    let repo = repo();
    let name = format!("find-{}.full.json", "a".repeat(64));
    repo.write(&format!(".loctree/mcp-response-payloads/{name}"), "{}\n");
    assert_nothing_changes(&repo, &mut repo.client());
}

/// A checkout that still holds the JSON snapshot of an old version.
fn repo_with_old_snapshot() -> Repo {
    let repo = repo();
    let old_cache = tempfile::TempDir::new().expect("old cache");
    Client::start_with(
        &repo.path(),
        old_cache.path(),
        &[("LOCT_SNAPSHOT_JSON", "1")],
    )
    .call("repo-view", json!({}));
    let mut queue = vec![old_cache.path().to_path_buf()];
    let mut snapshot = None;
    while let Some(dir) = queue.pop() {
        for entry in fs::read_dir(dir).expect("cache dir") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                queue.push(path);
            } else if path.file_name().is_some_and(|name| name == "snapshot.json") {
                snapshot = Some(path);
            }
        }
    }
    let body = fs::read_to_string(snapshot.expect("published JSON snapshot")).expect("snapshot");
    repo.write(".loctree/snapshot.json", &body);
    repo
}

/// Scans no longer read analysis results from files inside the scanned project.
#[test]
fn no_tool_migrates_an_old_snapshot_inside_the_checkout() {
    let repo = repo_with_old_snapshot();
    let old = repo.path().join(".loctree/snapshot.json");
    let before = fs::read(&old).expect("old snapshot");
    let mut client = repo.client();
    for (tool, arguments) in calls() {
        client.call(tool, arguments);
        let marker = repo.path().join(".loctree/.snapshot-migrated-to-cache");
        assert!(!marker.exists(), "{tool} wrote a migration marker");
    }
    assert_eq!(fs::read(&old).expect("old snapshot"), before);
}

#[test]
fn no_tool_writes_next_to_an_old_snapshot() {
    let repo = repo_with_old_snapshot();
    assert_nothing_changes(&repo, &mut repo.client());
}
