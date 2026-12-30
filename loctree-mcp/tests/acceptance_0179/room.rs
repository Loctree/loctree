//! `loct cache clean` next to a server that has answered for many projects.

use crate::support::{Client, Repo};
use loctree::cli::{DispatchResult, dispatch_command, parse_command};
use serde_json::json;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use tempfile::TempDir;

const LIMIT: &str = "ACCEPTANCE_CLEAN_LIMIT";

/// Not a check of its own: the program that the tests below start to clean.
/// The cache location is read from the environment, so it needs a process.
#[test]
fn cleaning_program() {
    let Ok(limit) = std::env::var(LIMIT) else {
        return;
    };
    let args = ["cache", "clean", "--max-size", &limit, "--force"].map(str::to_owned);
    let command = parse_command(&args).expect("arguments").expect("a command");
    let result = dispatch_command(&command);
    let DispatchResult::Exit(code) = result else {
        panic!("cleaning gave no exit code");
    };
    std::process::exit(code);
}

fn clean(cache: &Path, limit: u64) -> Output {
    let mut command = Command::new(std::env::current_exe().expect("test program"));
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("LOCT_") {
            command.env_remove(key);
        }
    }
    command
        .args(["--exact", "room::cleaning_program", "--nocapture"])
        .current_dir(cache)
        .env("HOME", cache)
        .env("LOCT_CACHE_DIR", cache)
        .env(LIMIT, limit.to_string())
        .output()
        .expect("clean")
}

fn text(output: &Output) -> String {
    format!(
        "{:?}\n{}{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn indexes(cache: &Path) -> usize {
    fs::read_dir(cache.join("checkouts"))
        .expect("checkouts")
        .filter(|entry| {
            let path = entry.as_ref().expect("checkout").path();
            path.join(loctree::snapshot_db::SNAPSHOT_DB_FILE).is_file()
        })
        .count()
}

/// Bytes that count against the limit, with every file counted once.
fn bytes(cache: &Path) -> u64 {
    let mut seen = BTreeMap::new();
    let mut queue: Vec<PathBuf> = ["projects", "checkouts", "blobs", "objects"]
        .map(|part| cache.join(part))
        .to_vec();
    while let Some(directory) = queue.pop() {
        let Ok(entries) = fs::read_dir(directory) else {
            continue;
        };
        for entry in entries {
            let path = entry.expect("cache entry").path();
            let meta = fs::symlink_metadata(&path).expect("metadata");
            if meta.is_dir() {
                queue.push(path);
            } else {
                seen.insert((meta.dev(), meta.ino()), meta.len());
            }
        }
    }
    seen.values().sum()
}

fn projects(count: usize) -> Vec<Repo> {
    (0..count)
        .map(|i| {
            let source = format!("export function name{i}() {{ return {i}; }}\n");
            Repo::tracked(&[("src/a.ts", source.as_str())])
        })
        .collect()
}

fn ask(client: &mut Client, projects: &[Repo]) {
    for (i, project) in projects.iter().enumerate() {
        let name = format!("name{i}");
        let id = client.send(
            "tools/call",
            json!({"name": "find", "arguments": {"name": name, "project": project.path()}}),
        );
        let found = client.text(id);
        assert!(found.contains("src/a.ts"), "project {i}: {found}");
    }
}

#[test]
fn cleaning_frees_projects_that_a_running_server_no_longer_holds() {
    let cache = TempDir::new().expect("cache");
    let projects = projects(5);
    let args = ["--snapshot-cache-capacity", "2"];
    let mut client = Client::start_with_args(&projects[0].path(), cache.path(), &[], &args);
    ask(&mut client, &projects);
    assert_eq!(indexes(cache.path()), 5);

    let cleaned = clean(cache.path(), 1000);
    let left = indexes(cache.path());
    assert!(left <= 2, "{left} indexes left: {}", text(&cleaned));
    ask(&mut client, &projects);
}

/// A server can run for weeks and keep every project of its reader in memory.
/// A limit that the cache can meet without those projects has to be met.
#[test]
fn cleaning_meets_its_limit_while_a_server_keeps_every_project() {
    let cache = TempDir::new().expect("cache");
    let projects = projects(6);
    let args = ["--snapshot-cache-capacity", "20"];
    let mut client = Client::start_with_args(&projects[0].path(), cache.path(), &[], &args);
    ask(&mut client, &projects);

    let before = bytes(cache.path());
    let cleaned = clean(cache.path(), before / 2);
    let after = bytes(cache.path());
    assert!(
        after <= before / 2,
        "{before} -> {after} bytes: {}",
        text(&cleaned)
    );
    assert_eq!(cleaned.status.code(), Some(0), "{}", text(&cleaned));
    ask(&mut client, &projects);
}
