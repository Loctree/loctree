//! Projects below the home directory, and caches in unusual places.

use crate::support::*;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;

/// Only the directory that is scanned has to stay free of cache files. A
/// repository around the home directory is not what is scanned.
#[test]
fn a_chosen_cache_below_a_version_controlled_home_is_used() {
    let lab = Lab::new();
    let home = lab.path("home");
    git(&home, &["init", "-q", "-b", "main"]);
    let notes = home.join("notes");
    write_sources(&notes);
    fs::write(notes.join("package.json"), "{}\n").unwrap();
    let cache = home.join("my-cache");
    let ran = lab.run_with(&notes, &["scan"], &[("LOCT_CACHE_DIR", &cache)]);
    assert!(ran.ok(), "{}", ran.text());
    assert!(cache.join("checkouts").is_dir());
}

#[test]
fn a_cache_inside_the_scanned_part_of_a_version_controlled_home_is_refused() {
    let lab = Lab::new();
    let home = lab.path("home");
    git(&home, &["init", "-q", "-b", "main"]);
    let notes = home.join("notes");
    write_sources(&notes);
    let before = tree(&notes);
    let cache = notes.join("cache");
    let ran = lab.run_with(&notes, &["scan"], &[("LOCT_CACHE_DIR", &cache)]);
    assert!(!ran.ok(), "{}", ran.text());
    assert_eq!(changed(&before, &notes), [""; 0]);
}

/// macOS keeps the default cache in `~/Library/Caches`.
#[cfg(target_os = "macos")]
#[test]
fn projects_next_to_the_default_cache_work_and_its_parents_are_refused() {
    let lab = Lab::new();
    let library = lab.path("home").join("Library");
    for place in ["project", "Caches/project"] {
        let root = library.join(place);
        write_sources(&root);
        assert_eq!(lab.exports(&root), EXPORTS, "{place}");
    }
    for parent in [library.clone(), library.join("Caches")] {
        let ran = lab.run(&parent, &["scan"]);
        assert!(!ran.ok(), "{parent:?}: {}", ran.text());
        // Nobody set the variable, so the advice has to say what to do.
        assert!(ran.err.contains("Set LOCT_CACHE_DIR"), "{}", ran.text());
    }
}

/// The same cache under two names is one cache, also for context notes and
/// the atlas, which check where their files are.
#[test]
fn a_cache_behind_a_link_serves_every_reader() {
    let lab = Lab::new();
    let root = lab.repo("project");
    let place = lab.path("other-volume");
    fs::create_dir(&place).unwrap();
    let link = lab.path("link");
    symlink(&place, &link).unwrap();
    for cache in [link.as_path(), &link.join("deeper"), Path::new(&place)] {
        let env = [("LOCT_CACHE_DIR", cache)];
        for args in [
            &["scan"][..],
            &["context"],
            &["find", "deadOne", "--no-rescan"],
            &["cache", "list", "--all"],
        ] {
            let ran = lab.run_with(&root, args, &env);
            assert!(ran.ok(), "{cache:?} {args:?}: {}", ran.text());
        }
        assert_eq!(lab.exports_with(&root, &env), EXPORTS);
    }
    let clean = ["cache", "clean", "--all", "--force"];
    let ran = lab.run_with(&lab.path("home"), &clean, &[("LOCT_CACHE_DIR", &link)]);
    assert!(ran.ok(), "{}", ran.text());
    assert!(place.is_dir());
}
