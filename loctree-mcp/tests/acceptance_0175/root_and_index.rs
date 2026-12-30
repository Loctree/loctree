//! Links above the checkout and an empty index give an honest answer.

use serde_json::json;

use crate::support::{MANIFEST, Repo};

#[cfg(unix)]
#[test]
fn an_ignored_target_link_above_the_checkout_does_not_hide_it() {
    let repo = Repo::tracked(&[
        MANIFEST,
        (".gitignore", "target\n"),
        ("src/lib.rs", "pub fn linked_probe() {}\n"),
    ]);
    std::os::unix::fs::symlink("..", repo.path().join("target")).expect("link");
    let mut client = repo.client();
    for mode in ["symbols", "literal", "regex"] {
        let raw = client.call("find", json!({"name": "linked_probe", "mode": mode}));
        assert!(raw.contains("src/lib.rs:1"), "{mode}: {raw}");
    }
    let view = client.call_json("repo-view", json!({}));
    assert_eq!(
        view["summary"]["files"], 3,
        "two files and the ignore list, nothing from above: {view}"
    );
}

#[test]
fn an_empty_index_is_an_error_and_not_a_clean_zero() {
    let repo = Repo::tracked(&[]);
    let mut client = repo.client();
    for mode in ["symbols", "literal", "regex", "who-imports", "where-symbol"] {
        let raw = client.call("find", json!({"name": "anything", "mode": mode}));
        assert!(raw.contains("0 indexed files"), "{mode}: {raw}");
        assert!(!raw.contains("\"complete\":true"), "{mode}: {raw}");
    }
}

/// The directory holds nothing but a repository that is not searched.
#[test]
fn a_directory_with_only_a_skipped_repository_is_not_complete() {
    let repo = Repo::tracked(&[MANIFEST, ("src/lib.rs", "pub fn known() {}\n")]);
    repo.write("vendor/library/lib.rs", "pub fn hidden_name() {}\n");
    let nested = repo.path().join("vendor/library");
    let done = std::process::Command::new("git")
        .current_dir(&nested)
        .args(["init", "-q"])
        .status();
    assert!(done.expect("git").success());
    let mut client = repo.client();
    for mode in ["literal", "regex"] {
        for file in ["vendor", "vendor/library"] {
            let raw = client.call(
                "find",
                json!({"name": "hidden_name", "mode": mode, "file": file}),
            );
            assert!(!raw.contains("\"complete\":true"), "{mode}, {file}: {raw}");
            assert!(!raw.contains("; complete"), "{mode}, {file}: {raw}");
        }
    }
}
