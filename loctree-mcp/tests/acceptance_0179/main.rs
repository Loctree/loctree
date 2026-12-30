//! Independent acceptance tests for 0.17.9: every tool answers from the
//! server's own cache, whatever `.loctree/` in the project contains, and a
//! server that runs for long leaves room for `loct cache clean`.

// The harness is shared with the 0.17.5 contract, which uses all of it.
#[cfg(unix)]
mod room;
#[allow(dead_code)]
#[path = "../acceptance_0175/support.rs"]
mod support;
#[cfg(unix)]
mod turns;

use serde_json::json;
use std::fs;
use std::path::Path;
use support::{Client, Repo};
use tempfile::TempDir;

const SOURCE: &str = "export function deadOne() { return 2; }\n";
/// Same length as `SOURCE`, with another export.
const OTHER_SOURCE: &str = "export function elseOne() { return 2; }\n";

fn write_dated(repo: &Repo, body: &str, modified: std::time::SystemTime) {
    repo.write("src/a.ts", body);
    let file = fs::File::options()
        .write(true)
        .open(repo.path().join("src/a.ts"))
        .expect("source");
    file.set_modified(modified).expect("mtime");
}

/// Copy a cache below `.loctree`, once as it is and once without directories.
fn copy_cache(from: &Path, base: &Path, local: &Path) {
    for entry in fs::read_dir(from).expect("cache directory") {
        let path = entry.expect("cache entry").path();
        let relative = path.strip_prefix(base).expect("below the cache");
        if path.is_dir() {
            if relative != Path::new("locks") {
                copy_cache(&path, base, local);
            }
            continue;
        }
        let nested = local.join(relative);
        fs::create_dir_all(nested.parent().expect("parent")).expect("directory");
        fs::copy(&path, nested).expect("copy");
        // The shared payload has no checkout paths, so it is not a snapshot
        // of this project. The published one is.
        if !relative.starts_with("objects") {
            fs::copy(&path, local.join(path.file_name().expect("name"))).expect("copy");
        }
    }
}

/// The snapshot that the JSON publication wrote below `at`.
fn published(at: &Path) -> std::path::PathBuf {
    let mut queue = vec![at.to_path_buf()];
    while let Some(directory) = queue.pop() {
        for entry in fs::read_dir(directory).expect("cache directory") {
            let path = entry.expect("cache entry").path();
            if path.is_dir() {
                queue.push(path);
            } else if path.ends_with("snapshot.json") {
                return path;
            }
        }
    }
    panic!("no published snapshot");
}

#[test]
fn no_tool_uses_an_analysis_kept_in_the_project() {
    let repo = Repo::tracked(&[
        ("src/a.ts", SOURCE),
        ("src/b.ts", "import { deadOne } from \"./a\";\ndeadOne();\n"),
    ]);
    repo.git(&["commit", "-q", "-m", "one"]);
    let source = repo.path().join("src/a.ts");
    let modified = fs::metadata(source)
        .and_then(|m| m.modified())
        .expect("mtime");

    write_dated(&repo, OTHER_SOURCE, modified);
    let local = repo.path().join(".loctree");
    for json in ["0", "1"] {
        let other = TempDir::new().expect("another cache");
        let env = [("LOCT_SNAPSHOT_JSON", json)];
        let env = if json == "1" { &env[..] } else { &[] };
        let mut client = Client::start_with(&repo.path(), other.path(), env);
        let found = client.call("find", json!({"name": "elseOne"}));
        assert!(found.contains("src/a.ts"), "{found}");
        client.call("context", json!({}));
        client.kill();
        fs::create_dir_all(&local).expect("project directory");
        copy_cache(other.path(), other.path(), &local);
    }
    write_dated(&repo, SOURCE, modified);
    // The older form: a snapshot of the current source with another name in it.
    let cache = TempDir::new().expect("cache of the older form");
    let mut client = Client::start_with(&repo.path(), cache.path(), &[("LOCT_SNAPSHOT_JSON", "1")]);
    client.call("find", json!({"name": "deadOne"}));
    client.kill();
    let snapshot = fs::read_to_string(published(&cache.path().join("projects")))
        .expect("published snapshot")
        .replace("deadOne", "elseOne");
    fs::write(local.join("snapshot.json"), snapshot).expect("project snapshot");
    assert!(local.join(loctree::snapshot_db::SNAPSHOT_DB_FILE).is_file());

    let before = repo.state();
    for (tool, arguments) in [
        ("repo-view", json!({"no_scan": true})),
        ("find", json!({"name": "deadOne"})),
        ("slice", json!({"file": "src/a.ts"})),
        ("impact", json!({"file": "src/a.ts"})),
        ("focus", json!({"directory": "src"})),
        ("follow", json!({"scope": "dead"})),
        ("diff", json!({"since": "HEAD"})),
        ("tree", json!({})),
        ("body", json!({"symbol": "deadOne"})),
        ("context", json!({})),
        ("context", json!({"format": "markdown"})),
    ] {
        // Every tool is the first one to ask, on a server without a cache.
        let cache = TempDir::new().expect("own cache");
        let mut client = Client::start(&repo.path(), cache.path());
        let answer = client.call(tool, arguments);
        assert!(!answer.contains("elseOne"), "{tool}: {answer}");
    }
    let mut client = repo.client();
    let found = client.call("find", json!({"name": "deadOne"}));
    assert!(found.contains("src/a.ts"), "{found}");
    assert!(repo.state() == before, "a tool changed the project");
}

/// The home directory can be a repository of settings. The command line and
/// the language server answer in a directory below it, so this one does too.
#[test]
fn a_directory_in_a_version_controlled_home_is_answered_with_the_default_cache() {
    let home = Repo::tracked(&[
        ("notes/src/a.ts", SOURCE),
        ("notes/package.json", "{}\n"),
        ("other/src/b.ts", OTHER_SOURCE),
    ]);
    let place = home.path();
    let env = [
        ("HOME", place.to_str().expect("path")),
        ("LOCT_CACHE_DIR", ""),
        ("XDG_CACHE_HOME", ""),
    ];
    let mut client = Client::start_with(&place.join("notes"), home.cache.path(), &env);
    let found = client.call("find", json!({"name": "deadOne"}));
    assert!(found.contains("src/a.ts"), "{found}");
    let other = client.call("find", json!({"name": "elseOne"}));
    assert!(!other.contains("src/b.ts"), "outside the project: {other}");
}
