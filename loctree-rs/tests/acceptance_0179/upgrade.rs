//! The first run after an upgrade.

use crate::support::*;
use std::fs;
use std::path::{Path, PathBuf};

fn store(cache: &Path) -> PathBuf {
    let mut found: Vec<PathBuf> = fs::read_dir(cache.join("checkouts"))
        .unwrap()
        .map(|entry| {
            entry
                .unwrap()
                .path()
                .join(loctree::snapshot_db::SNAPSHOT_DB_FILE)
        })
        .filter(|path| path.is_file())
        .collect();
    assert_eq!(found.len(), 1, "{found:?}");
    found.pop().unwrap()
}

/// Name an older analysis generation everywhere the store names its own.
fn make_older(store: &Path) {
    let db = rusqlite::Connection::open(store).unwrap();
    let current: String = db
        .query_row(
            "SELECT value FROM meta WHERE key = 'analysis_generation'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let older = "loctree-structural-v1-older";
    db.execute(
        "UPDATE meta SET value = ?2 WHERE value = ?1",
        [&current, older],
    )
    .unwrap();
    let changed = db
        .execute(
            "UPDATE sections SET payload_json = replace(payload_json, ?1, ?2) \
             WHERE name = 'metadata' AND instr(payload_json, ?1) > 0",
            [&current, older],
        )
        .unwrap();
    assert_eq!(changed, 1, "the snapshot names its analysis generation");
}

#[test]
fn an_index_of_an_older_version_is_rebuilt_once() {
    let lab = Lab::new();
    let root = lab.repo("project");
    let cache = lab.path("cache");
    let env = [("LOCT_CACHE_DIR", cache.as_path())];
    assert_eq!(lab.exports_with(&root, &env), EXPORTS);
    make_older(&store(&cache));

    let ran = lab.run_with(&root, &["find", "deadOne", "--fail-stale"], &env);
    assert!(!ran.ok(), "{}", ran.text());
    assert!(ran.text().contains("loct scan"), "{}", ran.text());
    assert_eq!(lab.exports_with(&root, &env), EXPORTS);
    let ran = lab.run_with(&root, &["find", "deadOne", "--no-rescan"], &env);
    assert!(ran.ok(), "the rebuilt index is usable: {}", ran.text());
}

/// Released versions keep their index in `snapshot-v15.db`. A server of such a
/// version may run for days next to a newer command line. If both write the
/// same file, every change of sides costs a full scan.
#[test]
fn an_index_that_an_older_version_still_uses_is_left_alone() {
    let lab = Lab::new();
    let root = lab.repo("project");
    let cache = lab.path("cache");
    let env = [("LOCT_CACHE_DIR", cache.as_path())];
    assert_eq!(lab.exports_with(&root, &env), EXPORTS);
    let own = store(&cache);
    make_older(&own);
    let theirs = own.with_file_name("snapshot-v15.db");
    fs::rename(&own, &theirs).unwrap();

    assert_eq!(lab.exports_with(&root, &env), EXPORTS);
    let generation: String = rusqlite::Connection::open(&theirs)
        .unwrap()
        .query_row(
            "SELECT value FROM meta WHERE key = 'analysis_generation'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        generation, "loctree-structural-v1-older",
        "the older version has to scan the project again"
    );
}

#[test]
fn doctor_distinguishes_another_version_from_a_damaged_current_index() {
    let lab = Lab::new();
    let root = lab.repo("project");
    let cache = lab.path("cache");
    let env = [("LOCT_CACHE_DIR", cache.as_path())];
    assert_eq!(lab.exports_with(&root, &env), EXPORTS);
    let current = store(&cache);
    make_older(&current);

    let diagnose = || {
        let ran = lab.run_with(&root, &["doctor"], &env);
        assert!(ran.ok(), "{}", ran.text());
        assert!(ran.text().contains("another version"), "{}", ran.text());
        assert!(ran.text().contains("Run `loct scan`"), "{}", ran.text());
    };
    diagnose();
    fs::rename(&current, current.with_file_name("snapshot-v15.db")).unwrap();
    diagnose();

    fs::write(&current, "damaged database").unwrap();
    let ran = lab.run_with(&root, &["doctor"], &env);
    assert!(!ran.ok(), "{}", ran.text());
    assert!(ran.text().contains("corrupt cache"), "{}", ran.text());
}

#[test]
fn no_rescan_answers_from_a_readable_older_index_with_a_warning() {
    let lab = Lab::new();
    let root = lab.repo("project");
    let cache = lab.path("cache");
    let env = [("LOCT_CACHE_DIR", cache.as_path())];
    assert_eq!(lab.exports_with(&root, &env), EXPORTS);
    let db = store(&cache);
    make_older(&db);
    append(&root.join("src/a.ts"), "export const newer = 1;\n");
    let before = fs::read(&db).unwrap();

    let ran = lab.run_with(&root, &["find", "deadOne", "--no-rescan", "--json"], &env);
    assert!(ran.ok() && ran.out.contains("deadOne"), "{}", ran.text());
    assert!(
        ran.err.contains("stale") && ran.err.contains("loctree-structural-v1-older"),
        "{}",
        ran.text()
    );
    assert_eq!(fs::read(&db).unwrap(), before);
}

#[test]
fn a_project_with_a_snapshot_of_an_older_version_is_scanned_again() {
    let lab = Lab::new();
    let root = lab.repo("project");
    lab.add_other_documents(&root);
    append(&root.join("src/a.ts"), "export const newer = 1;\n");
    let before = tree(&root);
    assert_eq!(lab.exports(&root), ["usedOne", "deadOne", "newer"]);
    assert_eq!(changed(&before, &root), [""; 0]);
}

/// The reader set the variable, perhaps long ago, and has to recognize it.
#[test]
fn a_refused_cache_location_is_shown_in_plain_words() {
    let lab = Lab::new();
    let root = lab.repo("project");
    let ran = lab.run_with(
        &root,
        &["scan"],
        &[("LOCT_CACHE_DIR", Path::new("my-cache"))],
    );
    assert!(!ran.ok());
    let text = ran.text();
    assert!(text.contains("LOCT_CACHE_DIR"), "{text}");
    assert!(text.contains("absolute"), "{text}");
    assert!(
        text.contains("my-cache"),
        "the refused value is missing: {text}"
    );
    assert!(!text.contains("Custom {"), "internal error form: {text}");
}

#[test]
fn cache_list_and_doctor_share_the_cache_override_rule() {
    let lab = Lab::new();
    let project = lab.repo("project");
    for args in [
        &["cache", "list"][..],
        &["cache", "list", "--all"],
        &["doctor"],
        &["doctor", "--list"],
    ] {
        let ran = lab.run_with(&project, args, &[("LOCT_CACHE_DIR", Path::new("my-cache"))]);
        assert!(!ran.ok(), "{args:?}: {}", ran.text());
        assert!(
            ran.err.contains("LOCT_CACHE_DIR")
                && ran.err.contains("my-cache")
                && ran.err.contains("absolute"),
            "{args:?}: {}",
            ran.text()
        );
    }
}

#[test]
fn global_cache_clean_accepts_a_cache_below_its_working_directory() {
    let lab = Lab::new();
    let project = lab.repo("project");
    let cache = lab.path("cache");
    let env = [("LOCT_CACHE_DIR", cache.as_path())];
    assert!(lab.run_with(&project, &["scan"], &env).ok());
    let parent = cache.parent().unwrap();
    let ran = lab.run_with(
        parent,
        &["cache", "clean", "--older-than", "9999d", "--force"],
        &env,
    );
    assert!(ran.ok(), "{}", ran.text());
    assert!(store(&cache).is_file());
}
