//! An answer describes the files that exist when it is given.

use crate::support::*;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const IMPACT: [&str; 3] = ["impact", "src/a.ts", "--json"];

/// The tree and Git's view of it are the same before and after. Only a
/// question was asked while one file was away.
#[test]
fn a_file_that_comes_back_is_in_the_next_answer() {
    let lab = Lab::new();
    let root = lab.repo("project");
    assert!(lab.run(&root, &IMPACT).out.contains("src/b.ts"));
    let source = root.join("src/b.ts");
    let kept = lab.path("kept.ts");
    fs::rename(&source, &kept).unwrap();
    let away = lab.run(&root, &IMPACT);
    assert!(!away.out.contains("src/b.ts"), "{}", away.text());
    fs::rename(&kept, &source).unwrap();
    let back = lab.run(&root, &IMPACT);
    assert!(back.ok(), "{}", back.text());
    assert!(back.out.contains("src/b.ts"), "{}", back.text());
}

/// A new consumer is either counted or named as missing from the answer.
#[test]
fn a_new_file_is_not_left_out_in_silence() {
    let lab = Lab::new();
    let root = lab.repo("project");
    assert!(lab.run(&root, &IMPACT).ok());
    fs::write(
        root.join("src/fresh.ts"),
        "import { usedOne } from \"./a\";\nexport const fresh = usedOne();\n",
    )
    .unwrap();
    let ran = lab.run(&root, &IMPACT);
    assert!(ran.ok(), "{}", ran.text());
    assert!(ran.text().contains("fresh.ts"), "{}", ran.text());
}

/// A tracked file that `.loctignore` leaves out is not part of any answer, so
/// an edit to it neither starts another scan nor makes a zero untrustworthy.
#[test]
fn an_edited_file_that_is_left_out_does_not_make_the_index_old() {
    let lab = Lab::new();
    let root = lab.repo("project");
    fs::write(root.join(".loctignore"), "excluded/\n").unwrap();
    fs::create_dir(root.join("excluded")).unwrap();
    fs::write(root.join("excluded/tool.ts"), "export const one = 1;\n").unwrap();
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-qm", "left out"]);
    let question = ["find", "--literal", "no_such_text", "--json"];
    assert!(lab.run(&root, &question).ok());
    fs::write(root.join("excluded/tool.ts"), "export const two = 2;\n").unwrap();
    let ran = lab.run(&root, &question);
    assert!(ran.ok(), "{}", ran.text());
    assert!(!ran.text().contains("rescanning"), "{}", ran.text());
    let answer: serde_json::Value = serde_json::from_str(&ran.out).unwrap();
    assert_eq!(
        answer["literal_trust"]["absence_trustworthy_for_scanned"],
        true,
        "{}",
        ran.text()
    );
}

/// Another program keeps saving a file, and a scan takes longer than the
/// time between two saves. The question still gets an answer.
#[test]
fn a_question_is_answered_while_a_file_keeps_changing() {
    let lab = Lab::new();
    let root = lab.repo("project");
    for i in 0..300 {
        let body: String = (0..20)
            .map(|k| format!("export function f{i}_{k}(a: number) {{ return a + {k}; }}\n"))
            .collect();
        fs::write(root.join(format!("src/m{i}.ts")), body).unwrap();
    }
    assert!(lab.run(&root, &IMPACT).ok());
    let stop = AtomicBool::new(false);
    let ran = std::thread::scope(|scope| {
        scope.spawn(|| {
            for i in 0.. {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                fs::write(
                    root.join("src/busy.ts"),
                    format!("export const v{i} = {i};\n"),
                )
                .unwrap();
                fs::write(root.join("src/m1.ts"), format!("export const w = {i};\n")).unwrap();
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        std::thread::sleep(Duration::from_millis(200));
        let ran = lab.run(&root, &IMPACT);
        stop.store(true, Ordering::Relaxed);
        ran
    });
    assert!(ran.ok(), "{}", ran.text());
    assert!(ran.out.contains("src/b.ts"), "{}", ran.text());
}

/// Many people ask about one busy checkout. A scan that starts after a
/// question answers it, also when files changed during that scan, so the
/// people who wait together share the scan instead of each doing their own.
#[test]
fn people_waiting_for_a_busy_checkout_share_a_scan() {
    const ASKERS: usize = 10;
    let lab = Lab::new();
    let root = lab.repo("project");
    for i in 0..600 {
        let body: String = (0..20)
            .map(|k| format!("export function f{i}_{k}(a: number) {{ return a + {k}; }}\n"))
            .collect();
        fs::write(root.join(format!("src/m{i}.ts")), body).unwrap();
    }
    assert!(lab.run(&root, &IMPACT).ok());
    let stop = AtomicBool::new(false);
    let answers: Vec<_> = std::thread::scope(|scope| {
        scope.spawn(|| {
            for i in 0.. {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                fs::write(root.join("src/m1.ts"), format!("export const w = {i};\n")).unwrap();
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        std::thread::sleep(Duration::from_millis(200));
        let askers: Vec<_> = (0..ASKERS)
            .map(|_| scope.spawn(|| lab.run(&root, &IMPACT)))
            .collect();
        let answers = askers.into_iter().map(|a| a.join().unwrap()).collect();
        stop.store(true, Ordering::Relaxed);
        answers
    });
    for ran in &answers {
        assert!(ran.ok(), "{}", ran.text());
        assert!(ran.out.contains("src/b.ts"), "{}", ran.text());
    }
    // The first scan can start before the last question was asked.
    let scans = answers
        .iter()
        .filter(|ran| ran.text().contains("rescanning"))
        .count();
    assert!(scans <= 4, "{scans} scans for {ASKERS} questions");
}

fn set_writable(root: &Path, writable: bool) {
    let mut queue = vec![root.to_path_buf()];
    while let Some(path) = queue.pop() {
        let directory = path.is_dir();
        let mode = match (directory, writable) {
            (true, true) => 0o755,
            (true, false) => 0o555,
            (false, true) => 0o644,
            (false, false) => 0o444,
        };
        if directory {
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            queue.extend(fs::read_dir(&path).unwrap().map(|e| e.unwrap().path()));
        }
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
    }
}

/// Needs a user without write access to its own read-only directories.
#[test]
fn a_saved_index_answers_from_a_cache_without_write_access() {
    let lab = Lab::new();
    let root = lab.repo("project");
    let cache = lab.path("cache");
    let env = [("LOCT_CACHE_DIR", cache.as_path())];
    assert!(lab.run_with(&root, &IMPACT, &env).ok());
    set_writable(&cache, false);
    let ran = lab.run_with(
        &root,
        &["impact", "src/a.ts", "--json", "--no-rescan"],
        &env,
    );
    set_writable(&cache, true);
    assert!(ran.ok(), "{}", ran.text());
    assert!(ran.out.contains("src/b.ts"), "{}", ran.text());
}

/// A person who gets no match learns which repository was not searched.
#[test]
fn a_zero_names_a_skipped_nested_repository() {
    let lab = Lab::new();
    let root = lab.repo("project");
    let nested = root.join("src/library");
    write_sources(&nested);
    git(&nested, &["init", "-q", "-b", "main"]);
    commit(&nested, "one");
    let ran = lab.run(&root, &["find", "--literal", "absentEverywhere"]);
    let text = ran.text();
    assert!(text.contains("src/library"), "{text}");
}

/// Every value of one key, wherever it is in the answer.
fn values(answer: &serde_json::Value, key: &str) -> Vec<serde_json::Value> {
    match answer {
        serde_json::Value::Object(fields) => fields
            .iter()
            .flat_map(|(name, value)| {
                let own = (name == key).then(|| value.clone());
                own.into_iter().chain(values(value, key))
            })
            .collect(),
        serde_json::Value::Array(items) => items.iter().flat_map(|v| values(v, key)).collect(),
        _ => Vec::new(),
    }
}

#[test]
fn a_zero_is_not_absolute_when_the_chosen_directory_holds_a_skipped_repository() {
    let lab = Lab::new();
    let root = lab.repo("project");
    let nested = root.join("src/library");
    write_sources(&nested);
    git(&nested, &["init", "-q", "-b", "main"]);
    commit(&nested, "one");
    let args = [
        "find",
        "--literal",
        "absentEverywhere",
        "--file",
        "src",
        "--json",
    ];
    let answer = lab.run(&root, &args).json();
    let trust = values(&answer, "absolute_absence_trustworthy");
    assert!(!trust.is_empty(), "{answer}");
    assert!(trust.iter().all(|value| value == false), "{answer}");
}

#[test]
fn a_zero_from_a_project_without_searched_files_proves_nothing() {
    let lab = Lab::new();
    let root = lab.path("project");
    fs::create_dir_all(root.join("big")).unwrap();
    fs::write(root.join("big/a.ts"), "export const hiddenName = 1;\n").unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    fs::create_dir_all(root.join(".git/info")).unwrap();
    fs::write(root.join(".git/info/exclude"), "big/\n").unwrap();
    let args = ["find", "--literal", "hiddenName", "--json"];
    let answer = lab.run(&root, &args).json();
    for key in ["absence_trustworthy", "absolute_absence_trustworthy"] {
        let trust = values(&answer, key);
        assert!(!trust.is_empty(), "{key}: {answer}");
        assert!(trust.iter().all(|value| value == false), "{key}: {answer}");
    }
}

/// `src/foo` is a skipped repository and `src/foo.ts` is a searched file.
#[test]
fn a_zero_is_not_absolute_when_a_file_has_the_name_of_a_skipped_repository() {
    let lab = Lab::new();
    let root = lab.repo("project");
    fs::write(root.join("src/foo.ts"), "export const other = 1;\n").unwrap();
    let nested = root.join("src/foo");
    write_sources(&nested);
    git(&nested, &["init", "-q", "-b", "main"]);
    commit(&nested, "one");
    for flag in ["--literal", "--regex"] {
        let args = ["find", flag, "deadOne", "--file", "src/foo", "--json"];
        let ran = lab.run(&root, &args);
        let answer: serde_json::Value = serde_json::from_str(&ran.out).expect("an answer");
        let trust = values(&answer, "absolute_absence_trustworthy");
        assert!(!trust.is_empty(), "{flag}: {answer}");
        assert!(trust.iter().all(|value| value == false), "{flag}: {answer}");
        assert!(ran.text().contains("nested_repo"), "{flag}: {answer}");
    }
}

/// One searched file next to the skipped repository, and many repositories.
#[test]
fn a_zero_in_a_directory_names_its_skipped_repository() {
    for others in [0, 60] {
        let lab = Lab::new();
        let root = lab.path("project");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/a.ts"), SOURCE).unwrap();
        for other in 0..others {
            let at = root.join(format!("aside/r{other:02}"));
            write_sources(&at);
            git(&at, &["init", "-q", "-b", "main"]);
        }
        let nested = root.join("src/library");
        write_sources(&nested);
        git(&nested, &["init", "-q", "-b", "main"]);
        git(&root, &["init", "-q", "-b", "main"]);
        for json in [&[][..], &["--json"]] {
            let args = ["find", "--literal", "absentEverywhere", "--file", "src"];
            let ran = lab.run(&root, &[&args, json].concat());
            let text = ran.text();
            assert!(text.contains("src/library"), "{others}, {json:?}: {text}");
        }
    }
}
