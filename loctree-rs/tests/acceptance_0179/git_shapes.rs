//! The same answers for every form a Git checkout can have.

use crate::support::*;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::Command;

/// Branch, commit and exports, then the exports after an edit and a commit.
fn assert_followed(lab: &Lab, root: &Path, branch: Option<&str>) {
    let head = git(root, &["rev-parse", "HEAD"]);
    let ran = lab.run(
        root,
        &["{b: .metadata.git_branch, c: .metadata.git_commit}"],
    );
    let meta = ran.json();
    if let Some(branch) = branch {
        assert_eq!(meta["b"], branch, "{meta}");
    }
    let commit = meta["c"]
        .as_str()
        .unwrap_or_else(|| panic!("commit: {meta}"));
    assert!(
        commit.len() >= 7 && head.starts_with(commit),
        "{commit} {head}"
    );
    assert_eq!(lab.exports(root), EXPORTS);

    append(&root.join("src/a.ts"), "export const edited = 1;\n");
    assert_eq!(lab.exports(root), ["usedOne", "deadOne", "edited"]);
    git(root, &["commit", "-q", "-a", "-m", "edit"]);
    append(&root.join("src/a.ts"), "export const again = 1;\n");
    assert_eq!(lab.exports(root), ["usedOne", "deadOne", "edited", "again"]);
    git(root, &["checkout", "-q", "--", "src/a.ts"]);
    assert_eq!(lab.exports(root), ["usedOne", "deadOne", "edited"]);
}

fn assert_history(lab: &Lab, root: &Path, commits: usize) {
    let found = lab.run(root, &["history", "src/a.ts", "--json"]).json();
    assert_eq!(
        found["commits"].as_array().unwrap().len(),
        commits,
        "{found}"
    );
}

#[test]
fn a_shallow_clone_is_followed() {
    let lab = Lab::new();
    let origin = lab.repo("origin");
    append(&origin.join("src/b.ts"), "// two\n");
    commit(&origin, "two");
    let clone = lab.path("clone");
    let url = format!("file://{}", origin.display());
    git(
        &lab.path("home"),
        &["clone", "-q", "--depth=1", &url, clone.to_str().unwrap()],
    );
    assert!(clone.join(".git/shallow").is_file());
    assert_followed(&lab, &clone, Some("main"));
    assert_history(&lab, &clone, 2);
}

#[test]
fn a_linked_worktree_and_a_worktree_of_a_bare_repository_are_followed() {
    let lab = Lab::new();
    let origin = lab.repo("origin");
    let linked = lab.path("linked");
    git(
        &origin,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "side",
            linked.to_str().unwrap(),
        ],
    );
    assert_followed(&lab, &linked, Some("side"));

    let bare = lab.path("parent.git");
    git(
        &origin,
        &["clone", "-q", "--bare", ".", bare.to_str().unwrap()],
    );
    let of_bare = lab.path("of-bare");
    git(
        &bare,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "work",
            of_bare.to_str().unwrap(),
        ],
    );
    assert_followed(&lab, &of_bare, Some("work"));
    assert_history(&lab, &of_bare, 2);
}

#[test]
fn a_detached_checkout_is_followed() {
    let lab = Lab::new();
    let root = lab.repo("project");
    git(&root, &["checkout", "-q", "--detach"]);
    assert_followed(&lab, &root, None);
}

#[test]
fn a_submodule_is_followed() {
    let lab = Lab::new();
    let part = lab.repo("part");
    let root = lab.repo("project");
    git(
        &root,
        &["submodule", "add", "-q", part.to_str().unwrap(), "part"],
    );
    assert_followed(&lab, &root.join("part"), Some("main"));
}

#[test]
fn a_sha256_repository_is_followed() {
    let lab = Lab::new();
    let root = lab.path("project");
    write_sources(&root);
    git(
        &root,
        &["init", "-q", "-b", "main", "--object-format=sha256"],
    );
    commit(&root, "one");
    assert_eq!(git(&root, &["rev-parse", "HEAD"]).len(), 64);
    assert_followed(&lab, &root, Some("main"));
}

#[test]
fn a_remote_that_is_not_utf8_is_accepted() {
    let lab = Lab::new();
    let root = lab.repo("project");
    let status = Command::new("git")
        .current_dir(&root)
        .args(["config", "remote.origin.url"])
        .arg(OsStr::from_bytes(
            b"https://example.invalid/caf\xe9/project.git",
        ))
        .status()
        .unwrap();
    assert!(status.success());
    let config = fs::read(root.join(".git/config")).unwrap();
    assert!(config.contains(&0xe9), "the byte is stored as given");
    assert_followed(&lab, &root, Some("main"));
    assert_history(&lab, &root, 2);
}
