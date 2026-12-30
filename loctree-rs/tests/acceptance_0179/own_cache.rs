//! Scans use only their own cache, and that cache is outside the project.

use crate::support::*;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;

/// Commands that answer from a snapshot, a report or an atlas.
const READERS: &[&[&str]] = &[
    &["scan"],
    &["auto"],
    &["report", "--output", "HOME/report.html"],
    &["snapshot", "export", "HOME/export.json"],
    &["context", "--full", "--json", "--no-aicx"],
    &["dead", "--json"],
    &["findings"],
    &["--artifact", "findings", "."],
    &["--artifact", "agent", "."],
    &["find", "deadOne", "--json"],
    &["slice", "src/a.ts", "--json"],
    &["focus", "src", "--json"],
    &["twins", "--json"],
    &["diff", "--since", "HEAD", "--json"],
    &["repo-view", "--json"],
    &["audit", "--json"],
];

fn readers_use_only_their_own_cache(mode: &[(&str, &Path)]) {
    let lab = Lab::new();
    let root = lab.repo("project");
    lab.add_other_documents(&root);
    let before = tree(&root);
    let home = lab.path("home");

    for reader in READERS {
        // Each reader starts without a cache and has to make its own.
        fs::remove_dir_all(&home).unwrap();
        fs::create_dir(&home).unwrap();
        let place = home.to_string_lossy();
        let args: Vec<String> = reader
            .iter()
            .map(|arg| arg.replace("HOME", &place))
            .collect();
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let ran = lab.run_with(&root, &args, mode);
        assert!(
            !ran.text().contains(OTHER_NAME),
            "{reader:?}: {}",
            ran.text()
        );
        for (name, bytes) in tree(&home) {
            let found = bytes
                .windows(OTHER_NAME.len())
                .any(|part| part == OTHER_NAME.as_bytes());
            assert!(!found, "{reader:?} kept another analysis in {name}");
        }
        assert_eq!(lab.exports_with(&root, mode), EXPORTS, "after {reader:?}");
    }
    assert_eq!(changed(&before, &root), [""; 0]);
}

#[test]
fn readers_use_only_their_own_cache_by_default() {
    readers_use_only_their_own_cache(&[]);
}

#[test]
fn readers_use_only_their_own_cache_with_json_publication() {
    readers_use_only_their_own_cache(&[("LOCT_SNAPSHOT_JSON", Path::new("1"))]);
}

#[test]
fn readers_that_may_not_scan_report_a_missing_snapshot() {
    let lab = Lab::new();
    let root = lab.repo("project");
    lab.add_other_documents(&root);
    for args in [
        &["find", "deadOne", "--no-rescan"][..],
        &["find", "deadOne", "--fail-stale"],
        &["snapshot", "export", "../export.json"],
    ] {
        let ran = lab.run(&root, args);
        assert!(!ran.ok(), "{args:?} answered: {}", ran.text());
        assert!(!ran.text().contains(OTHER_NAME), "{args:?}: {}", ran.text());
    }
    let ran = lab.run(&root, &["context", "--no-scan", "--no-aicx"]);
    assert!(ran.text().contains("no snapshot"), "{}", ran.text());
    assert!(!ran.text().contains(OTHER_NAME), "{}", ran.text());
}

/// The library entry point has the same contract as the program. The test
/// binary starts itself, because the cache location is process-wide.
#[test]
fn library_load_uses_only_its_own_cache() {
    const CHILD: &str = "LOCTREE_ACCEPTANCE_LIBRARY_ROOT";
    if let Some(root) = std::env::var_os(CHILD) {
        let found = loctree::snapshot::Snapshot::load(Path::new(&root));
        println!(
            "library load: {}",
            if found.is_ok() { "found" } else { "missing" }
        );
        return;
    }
    let lab = Lab::new();
    let root = lab.repo("project");
    lab.add_other_documents(&root);
    let load = || {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["library_load_uses_only_its_own_cache", "--nocapture"])
            .env(CHILD, &root)
            .env("LOCT_CACHE_DIR", lab.path("library-cache"))
            .env_remove("LOCT_SNAPSHOT_JSON")
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    let text = load();
    assert!(text.contains("library load: missing"), "{text}");
    let cache = lab.path("library-cache");
    assert!(
        lab.run_with(&root, &["scan"], &[("LOCT_CACHE_DIR", &cache)])
            .ok()
    );
    let text = load();
    assert!(text.contains("library load: found"), "{text}");
}

#[test]
fn a_cache_inside_the_project_is_refused() {
    let lab = Lab::new();
    let root = lab.repo("project");
    fs::create_dir(root.join("inside")).unwrap();
    symlink(root.join("inside"), root.join("link-in")).unwrap();
    symlink(root.join("inside"), lab.path("link-out")).unwrap();
    let before = tree(&root);
    for json in [false, true] {
        for place in [
            Path::new(".loctree").to_path_buf(),
            Path::new("cache/loctree").to_path_buf(),
            root.join(".loctree"),
            root.join("not/yet/there"),
            root.join(".git/cache"),
            root.join("link-in/cache"),
            root.join("src/../inside"),
            lab.path("link-out"),
            lab.path("link-out/cache"),
        ] {
            let mut env = vec![("LOCT_CACHE_DIR", place.as_path())];
            if json {
                env.push(("LOCT_SNAPSHOT_JSON", Path::new("1")));
            }
            let ran = lab.run_with(&root, &["scan"], &env);
            assert!(!ran.ok(), "{place:?} accepted: {}", ran.text());
            assert!(ran.text().contains("LOCT_CACHE_DIR"), "{}", ran.text());
            assert_eq!(changed(&before, &root), [""; 0], "{place:?}");
        }
    }
}

/// Needs a file system that ignores letter case, as macOS has by default.
#[cfg(target_os = "macos")]
#[test]
fn letter_case_does_not_hide_a_cache_inside_the_project() {
    let lab = Lab::new();
    let root = lab.repo("project");
    let other_case = lab.path("PROJECT");
    if !other_case.exists() {
        return;
    }
    for place in [other_case.join("cache"), other_case.join("SRC")] {
        let ran = lab.run_with(&root, &["scan"], &[("LOCT_CACHE_DIR", &place)]);
        assert!(!ran.ok(), "{place:?} accepted: {}", ran.text());
    }
    assert_eq!(lab.exports(&other_case), EXPORTS);
    assert_eq!(lab.exports(&root), EXPORTS);
}

#[test]
fn a_link_to_a_checkout_shares_its_cache() {
    let lab = Lab::new();
    let root = lab.repo("project");
    lab.add_other_documents(&root);
    let link = lab.path("link");
    symlink(&root, &link).unwrap();
    let cache = lab.path("cache");
    let env = [("LOCT_CACHE_DIR", cache.as_path())];
    assert_eq!(lab.exports_with(&root, &env), EXPORTS);
    assert_eq!(lab.exports_with(&link, &env), EXPORTS);
    let buckets = fs::read_dir(cache.join("checkouts"))
        .unwrap()
        .filter(|entry| entry.as_ref().unwrap().path().is_dir())
        .count();
    assert_eq!(buckets, 1);
}

#[test]
fn worktrees_submodules_and_nested_projects_use_their_own_cache() {
    let lab = Lab::new();
    let root = lab.repo("project");
    let worktree = lab.path("worktree");
    git(
        &root,
        &["worktree", "add", "-q", worktree.to_str().unwrap()],
    );
    lab.add_other_documents(&worktree);

    let part = lab.repo("part");
    git(
        &root,
        &["submodule", "add", "-q", part.to_str().unwrap(), "part"],
    );
    let submodule = root.join("part");
    lab.add_other_documents(&submodule);

    let nested = root.join("nested");
    write_sources(&nested);
    fs::create_dir(nested.join(".loctree")).unwrap();
    fs::write(nested.join(".loctree/config.toml"), "").unwrap();
    lab.add_other_documents(&nested);

    for checkout in [&worktree, &submodule, &nested] {
        assert_eq!(lab.exports(checkout), EXPORTS, "{checkout:?}");
    }
}

/// The variable is not set here, so its default has to be usable.
#[test]
fn a_plain_directory_in_a_version_controlled_home_uses_the_default_cache() {
    let lab = Lab::new();
    let home = lab.path("home");
    git(&home, &["init", "-q", "-b", "main"]);
    let notes = home.join("notes");
    write_sources(&notes);
    fs::create_dir(notes.join(".loctree")).unwrap();
    fs::write(notes.join(".loctree/config.toml"), "").unwrap();
    let ran = lab.run(&notes, &["scan"]);
    assert!(ran.ok(), "exit {:?}: {}", ran.code, ran.text());
    assert_eq!(lab.exports(&notes), EXPORTS);
}

#[test]
fn a_git_home_allows_scanning_a_plain_subdirectory_without_opt_in() {
    let lab = Lab::new();
    let home = lab.path("home");
    git(&home, &["init", "-q", "-b", "main"]);
    let notes = home.join("notes");
    write_sources(&notes);
    for (cwd, args) in [
        (notes.as_path(), vec!["scan"]),
        (home.as_path(), vec!["scan", notes.to_str().unwrap()]),
    ] {
        let ran: Ran = lab
            .loct(cwd)
            .env_remove("LOCT_ALLOW_NON_GIT_ROOT")
            .args(args)
            .output()
            .unwrap()
            .into();
        assert!(ran.ok(), "{}", ran.text());
    }
    let ran: Ran = lab
        .loct(&home)
        .env_remove("LOCT_ALLOW_NON_GIT_ROOT")
        .arg("scan")
        .output()
        .unwrap()
        .into();
    assert!(
        !ran.ok() && ran.err.contains("refusing to scan the home directory"),
        "{}",
        ran.text()
    );
    assert_eq!(lab.exports(&notes), EXPORTS);
}
