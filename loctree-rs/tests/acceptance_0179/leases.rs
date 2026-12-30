//! An index in use is protected by a lock that ends with its holder.

use crate::support::*;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

struct Watch(Child);

impl Drop for Watch {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn indexes(cache: &Path) -> usize {
    let Ok(entries) = fs::read_dir(cache.join("checkouts")) else {
        return 0;
    };
    entries
        .filter(|entry| {
            let path = entry.as_ref().unwrap().path();
            path.join(loctree::snapshot_db::SNAPSHOT_DB_FILE).is_file()
        })
        .count()
}

fn locks(cache: &Path) -> Vec<PathBuf> {
    fs::read_dir(cache.join("locks"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect()
}

fn watch(lab: &Lab, root: &Path, cache: &Path) -> Watch {
    let mut command = lab.loct(root);
    command
        .arg("watch")
        .env("LOCT_CACHE_DIR", cache)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let watch = Watch(command.spawn().unwrap());
    let env = [("LOCT_CACHE_DIR", cache)];
    let started = Instant::now();
    while !lab
        .run_with(root, &["find", "deadOne", "--no-rescan"], &env)
        .ok()
    {
        assert!(started.elapsed() < DEADLINE, "the watch made no index");
        std::thread::sleep(Duration::from_millis(100));
    }
    watch
}

const CLEAN: [&str; 5] = ["cache", "clean", "--max-size", "1KB", "--force"];

#[test]
fn a_killed_holder_does_not_keep_its_index() {
    let lab = Lab::new();
    let root = lab.repo("project");
    let cache = lab.path("cache");
    let env = [("LOCT_CACHE_DIR", cache.as_path())];
    let mut held = watch(&lab, &root, &cache);
    assert!(!lab.run_with(&lab.path("home"), &CLEAN, &env).ok());
    assert_eq!(indexes(&cache), 1);

    // SIGKILL: no destructor of the holder runs.
    held.0.kill().unwrap();
    held.0.wait().unwrap();
    let ran = lab.run_with(&lab.path("home"), &CLEAN, &env);
    assert!(ran.ok(), "{}", ran.text());
    assert_eq!(indexes(&cache), 0);
}

/// The number written into a lock file is information for people. Another
/// program can have it by now.
#[test]
fn a_process_number_in_a_lock_file_protects_and_blocks_nothing() {
    let lab = Lab::new();
    let root = lab.repo("project");
    let cache = lab.path("cache");
    let env = [("LOCT_CACHE_DIR", cache.as_path())];
    assert_eq!(lab.exports_with(&root, &env), EXPORTS);
    let forge = || {
        for lock in locks(&cache) {
            fs::write(lock, format!("{}\ncache clean\n", std::process::id())).unwrap();
        }
    };
    forge();
    for args in [
        &["find", "deadOne"][..],
        &["find", "deadOne", "--no-rescan"],
        &["scan"],
    ] {
        let ran = lab.run_with(&root, args, &env);
        assert!(ran.ok(), "{args:?}: {}", ran.text());
        assert!(!ran.err.contains("is running"), "{args:?}: {}", ran.err);
    }
    forge();
    let ran = lab.run_with(&lab.path("home"), &CLEAN, &env);
    assert!(ran.ok(), "{}", ran.text());
    assert_eq!(indexes(&cache), 0);
}

/// A question never waits for ever, also when cleaning itself hangs.
#[test]
fn a_question_ends_when_a_lock_is_never_released() {
    let lab = Lab::new();
    let root = lab.repo("project");
    let cache = lab.path("cache");
    let env = [("LOCT_CACHE_DIR", cache.as_path())];
    assert_eq!(lab.exports_with(&root, &env), EXPORTS);
    let held: Vec<File> = locks(&cache)
        .into_iter()
        .map(|path| {
            let file = File::options().read(true).write(true).open(path).unwrap();
            file.lock().unwrap();
            file
        })
        .collect();
    assert!(!held.is_empty());
    let env = [
        ("LOCT_CACHE_DIR", cache.as_path()),
        ("LOCT_LOCK_TIMEOUT_MS", Path::new("300")),
    ];
    let ran = lab.run_with(&root, &["find", "deadOne"], &env);
    assert!(!ran.ok(), "{}", ran.text());
    assert!(ran.err.contains("timed out"), "{}", ran.text());
    let slice = lab.run_with(&root, &["slice", "src/a.ts"], &env);
    assert!(!slice.ok(), "{}", slice.text());
    assert!(slice.err.contains("timed out"), "{}", slice.text());
    assert!(!slice.err.contains("Custom {"), "{}", slice.text());
    drop(held);
    assert_eq!(lab.exports_with(&root, &env), EXPORTS);
}

#[test]
fn parallel_questions_publish_one_generation_per_source_state() {
    let lab = Lab::new();
    let root = lab.repo("project");
    let cache = lab.path("cache");
    let env = [("LOCT_CACHE_DIR", cache.as_path())];
    let args = ["slice", "src/a.ts", "--json"];
    for (round, scan_notice) in ["running initial scan", "rescanning"]
        .into_iter()
        .enumerate()
    {
        let start = std::sync::Barrier::new(4);
        let answers = std::thread::scope(|scope| {
            let start = &start;
            let (lab, root, env) = (&lab, &root, &env);
            let threads: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(move || {
                        start.wait();
                        lab.run_with(root, &args, env)
                    })
                })
                .collect();
            threads
                .into_iter()
                .map(|thread| thread.join().unwrap())
                .collect::<Vec<_>>()
        });
        let serial = lab.run_with(&root, &args, &env);
        assert!(serial.ok(), "{}", serial.text());
        for answer in &answers {
            assert!(answer.ok(), "{}", answer.text());
            assert_eq!(answer.out, serial.out);
        }
        assert_eq!(
            answers
                .iter()
                .filter(|answer| answer.err.contains(scan_notice))
                .count(),
            1,
            "round {round}: {:?}",
            answers.iter().map(|answer| &answer.err).collect::<Vec<_>>()
        );
        if round == 0 {
            fs::write(root.join("src/a.ts"), OTHER_SOURCE).unwrap();
        }
    }
}

/// Questions, scans, watches and cleaning at the same time. Each question
/// gets its right answer. `LOCT_ACCEPTANCE_SOAK_SECS` makes the run longer.
#[test]
fn questions_are_answered_during_scans_watches_and_cleaning() {
    let seconds = std::env::var("LOCT_ACCEPTANCE_SOAK_SECS")
        .ok()
        .and_then(|text| text.parse().ok())
        .unwrap_or(6);
    let lab = Lab::new();
    let cache = lab.path("cache");
    let env = [("LOCT_CACHE_DIR", cache.as_path())];
    let roots: Vec<_> = (0..3).map(|i| lab.repo(&format!("project{i}"))).collect();
    let _watches: Vec<_> = roots[..2].iter().map(|r| watch(&lab, r, &cache)).collect();
    let stop = AtomicBool::new(false);
    let answers = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for (i, root) in roots.iter().enumerate() {
            let (lab, stop, answers) = (&lab, &stop, &answers);
            scope.spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let ran = lab.run_with(root, &["find", "deadOne", "--json"], &env);
                    if !ran.ok() || !ran.out.contains("src/a.ts") {
                        stop.store(true, Ordering::Relaxed);
                        panic!("project {i}, {:?}: {}", ran.code, ran.text());
                    }
                    answers.fetch_add(1, Ordering::Relaxed);
                }
            });
        }
        let (lab, stop, roots) = (&lab, &stop, &roots);
        scope.spawn(move || {
            for step in 0.. {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                let text = format!("export const step = {step};\n");
                fs::write(roots[step % 3].join("src/c.ts"), text).unwrap();
                lab.run_with(&roots[step % 3], &["scan"], &env);
            }
        });
        scope.spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let ran = lab.run_with(&lab.path("home"), &CLEAN, &env);
                assert!(matches!(ran.code, Some(0 | 1)), "{}", ran.text());
            }
        });
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(seconds) && !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(50));
        }
        stop.store(true, Ordering::Relaxed);
    });
    assert!(answers.load(Ordering::Relaxed) >= 3);
}

/// Some indexes are in use. The others still go when a limit asks for it.
#[test]
fn cleaning_removes_free_indexes_when_the_limit_is_out_of_reach() {
    let lab = Lab::new();
    let cache = lab.path("cache");
    let env = [("LOCT_CACHE_DIR", cache.as_path())];
    for name in ["free", "other", "held"] {
        assert!(lab.run_with(&lab.repo(name), &["scan"], &env).ok());
    }
    let watched = lab.path("held");
    let _watch = watch(&lab, &watched, &cache);
    assert_eq!(indexes(&cache), 3);

    let ran = lab.run_with(&lab.path("home"), &CLEAN, &env);
    let left = indexes(&cache);
    assert_eq!(left, 1, "only the watched one stays: {}", ran.text());
    assert!(ran.text().contains("in use"), "{}", ran.text());
}
