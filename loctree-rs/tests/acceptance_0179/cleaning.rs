//! `loct cache clean` next to running programs, links and byte limits.

use crate::support::*;
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn stores(cache: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(cache.join("checkouts")) else {
        return Vec::new();
    };
    entries
        .map(|entry| {
            entry
                .unwrap()
                .path()
                .join(loctree::snapshot_db::SNAPSHOT_DB_FILE)
        })
        .filter(|path| path.is_file())
        .collect()
}

/// Bytes that count against `--max-size`, with every file counted once.
fn cache_bytes(cache: &Path) -> u64 {
    let mut seen = std::collections::BTreeMap::new();
    for (name, _) in tree(cache) {
        let counted = ["projects", "checkouts", "blobs", "objects"];
        if counted.iter().any(|part| name.starts_with(part)) {
            let meta = fs::symlink_metadata(cache.join(name)).unwrap();
            seen.insert((meta.dev(), meta.ino()), meta.len());
        }
    }
    seen.values().sum()
}

/// A program that watches a project keeps using its index between changes.
#[test]
fn cleaning_keeps_the_index_of_a_watched_project() {
    let lab = Lab::new();
    let root = lab.repo("project");
    let cache = lab.path("cache");
    let env = [("LOCT_CACHE_DIR", cache.as_path())];
    let mut command = lab.loct(&root);
    command
        .arg("watch")
        .env("LOCT_CACHE_DIR", &cache)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut watch = Running(command.spawn().unwrap());
    let started = Instant::now();
    while !lab
        .run_with(&root, &["find", "deadOne", "--no-rescan"], &env)
        .ok()
    {
        assert!(started.elapsed() < DEADLINE, "the watch made no index");
        std::thread::sleep(Duration::from_millis(100));
    }

    let clean = ["cache", "clean", "--max-size", "1KB", "--force"];
    let ran = lab.run_with(&lab.path("home"), &clean, &env);
    assert!(watch.0.try_wait().unwrap().is_none(), "the watch ended");
    assert_eq!(stores(&cache).len(), 1, "index removed: {}", ran.text());
    assert!(!ran.ok(), "the limit was not reached: {}", ran.text());
}

#[test]
fn a_file_outside_the_cache_survives_when_it_shares_data_with_a_snapshot() {
    let lab = Lab::new();
    let root = lab.repo("project");
    let cache = lab.path("cache");
    let env = [
        ("LOCT_CACHE_DIR", cache.as_path()),
        ("LOCT_SNAPSHOT_JSON", Path::new("1")),
    ];
    assert!(lab.run_with(&root, &["scan"], &env).ok());
    let kept = lab.path("kept.json");
    let shared = tree(&cache)
        .into_keys()
        .find(|name| name.starts_with("projects") && name.ends_with("/snapshot.json"))
        .expect("a published snapshot");
    fs::hard_link(cache.join(shared), &kept).unwrap();
    let before = fs::read(&kept).unwrap();

    let clean = ["cache", "clean", "--all", "--force"];
    let ran = lab.run_with(&root, &clean, &env[..1]);
    assert!(ran.ok(), "{}", ran.text());
    assert_eq!(fs::read(&kept).unwrap(), before);
    assert!(stores(&cache).is_empty());
    assert_eq!(lab.exports_with(&root, &env), EXPORTS);
}

#[test]
fn limits_and_totals_use_the_same_decimal_units() {
    let lab = Lab::new();
    let cache = lab.path("cache");
    let env = [("LOCT_CACHE_DIR", cache.as_path())];
    for name in ["one", "two"] {
        assert!(lab.run_with(&lab.repo(name), &["scan"], &env).ok());
    }
    let home = lab.path("home");
    let bytes = cache_bytes(&cache);
    let shown = format!("{:.1}KB", bytes as f64 / 1000.0);
    let run = |args: &[&str]| lab.run_with(&home, args, &env);

    let exact = bytes.to_string();
    let ran = run(&["cache", "clean", "--max-size", &exact, "--force"]);
    assert!(ran.ok(), "{}", ran.text());
    assert_eq!(stores(&cache).len(), 2, "the cache fits: {}", ran.text());
    assert!(ran.text().contains(&shown), "{shown}: {}", ran.text());
    let listed = run(&["cache", "list", "--all"]);
    assert!(listed.text().contains(&shown), "{shown}: {}", listed.text());

    let under = (bytes - 1000).to_string();
    let ran = run(&["cache", "clean", "--max-size", &under]);
    assert_eq!(ran.code, Some(1), "nothing was confirmed: {}", ran.text());
    assert_eq!(stores(&cache).len(), 2);
    let ran = run(&["cache", "clean", "--max-size", "1XB", "--force"]);
    assert_eq!(ran.code, Some(2), "{}", ran.text());
    let ran = run(&["cache", "clean", "--max-size", &under, "--force"]);
    assert_eq!(ran.code, Some(0), "{}", ran.text());
    assert_eq!(stores(&cache).len(), 1);
    assert!(cache_bytes(&cache) < bytes);
}

/// Success means that the cache fits, also when the limit is missed by one
/// byte. Two projects with equal files share analysis rows here.
#[test]
fn a_forced_clean_that_succeeds_is_within_the_limit() {
    let lab = Lab::new();
    let cache = lab.path("cache");
    let env = [("LOCT_CACHE_DIR", cache.as_path())];
    for name in ["one", "two"] {
        assert!(lab.run_with(&lab.repo(name), &["scan"], &env).ok());
    }
    let limit = cache_bytes(&cache) - 1;
    let clean = [
        "cache",
        "clean",
        "--max-size",
        &limit.to_string(),
        "--force",
    ];
    let ran = lab.run_with(&lab.path("home"), &clean, &env);
    let left = cache_bytes(&cache);
    assert!(
        !ran.ok() || left <= limit,
        "{left} bytes stay, the limit is {limit}: {}",
        ran.text()
    );
}

/// A question on a changed project scans first and answers then. Cleaning
/// between the two steps may cost time, but not the answer. The question is
/// stopped as soon as it reports the finished scan, so that cleaning always
/// has its turn there.
#[test]
fn a_question_is_answered_when_the_cache_is_cleaned_after_its_scan() {
    let lab = Lab::new();
    let root = lab.repo("project");
    let cache = lab.path("cache");
    let env = [("LOCT_CACHE_DIR", cache.as_path())];
    let home = lab.path("home");
    for step in 0..8 {
        let text = format!("export const step{step} = 1;\n");
        fs::write(root.join("src/a.ts"), text).unwrap();
        let mut child = lab
            .loct(&root)
            .arg("[.files[].exports[].name]")
            .env("LOCT_CACHE_DIR", &cache)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let pid = Pid::from_raw(child.id().try_into().unwrap());
        let mut log = BufReader::new(child.stderr.take().unwrap());
        let mut said = String::new();
        while !said.contains("Status") && log.read_line(&mut said).unwrap() > 0 {}
        assert!(said.contains("Status"), "step {step}: {said}");

        kill(pid, Signal::SIGSTOP).unwrap();
        let clean = ["cache", "clean", "--max-size", "1KB", "--force"];
        let cleaned = lab.run_with(&home, &clean, &env);
        kill(pid, Signal::SIGCONT).unwrap();

        log.read_to_string(&mut said).unwrap();
        let output = child.wait_with_output().unwrap();
        let answer = String::from_utf8_lossy(&output.stdout);
        assert!(
            matches!(cleaned.code, Some(0 | 1)),
            "step {step}: {}",
            cleaned.text()
        );
        assert!(
            output.status.success() && answer.contains(&format!("\"step{step}\"")),
            "step {step}, {:?}: {answer}{said}",
            output.status
        );
    }
}
