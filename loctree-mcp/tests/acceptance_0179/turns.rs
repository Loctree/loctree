//! A short question about one project does not wait for work on others.

use crate::support::{ANSWER_DEADLINE, Client, Repo};
use serde_json::{Value, json};
use std::fs::{self, File};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};
use tempfile::TempDir;

/// Far above a warm answer of a debug build. The other work never ends before
/// the test ends it, so the limit only separates "answered" from "waits".
const LIMIT: Duration = Duration::from_secs(20);

fn project(name: &str) -> Repo {
    let source = format!("export function {name}() {{ return 1; }}\n");
    Repo::tracked(&[("src/a.ts", source.as_str())])
}

fn post(client: &mut Client, tool: &str, project: &Path, mut arguments: Value) -> u64 {
    arguments["project"] = json!(project);
    client.send("tools/call", json!({"name": tool, "arguments": arguments}))
}

fn find(client: &mut Client, project: &Path, name: &str) -> u64 {
    post(client, "find", project, json!({"name": name}))
}

fn writer_locks(cache: &Path) -> Vec<PathBuf> {
    fs::read_dir(cache.join("locks"))
        .expect("locks")
        .map(|entry| entry.expect("lock").path())
        .filter(|path| path.to_string_lossy().ends_with(".v15.lock"))
        .collect()
}

/// Two other checkouts have changed and wait for a slow writer.
fn ask_next_to_two_waiting_projects(edited: bool) {
    let cache = TempDir::new().expect("cache");
    let others = [project("one"), project("two")];
    let small = project("small");
    let args = ["--snapshot-cache-capacity", "4"];
    let mut client = Client::start_with_args(&small.path(), cache.path(), &[], &args);
    for (repo, name) in others.iter().zip(["one", "two"]) {
        let id = find(&mut client, &repo.path(), name);
        assert!(client.text(id).contains("src/a.ts"));
    }
    let held: Vec<File> = writer_locks(cache.path())
        .into_iter()
        .map(|path| {
            let file = File::options().read(true).write(true).open(path);
            let file = file.expect("lock file");
            file.lock().expect("lock");
            file
        })
        .collect();
    assert_eq!(held.len(), 2);
    let id = find(&mut client, &small.path(), "small");
    assert!(client.text(id).contains("src/a.ts"));

    for repo in &others {
        repo.write("src/a.ts", "export function changed() { return 2; }\n");
        find(&mut client, &repo.path(), "changed");
    }
    thread::sleep(Duration::from_secs(1));
    if edited {
        small.write("src/a.ts", "export function smaller() { return 1; }\n");
    }
    let name = if edited { "smaller" } else { "small" };
    let id = find(&mut client, &small.path(), name);
    let answer = client.try_answer(id, LIMIT);
    drop(held);
    let answer = answer.expect("an answer while the other projects still wait");
    assert!(answer.to_string().contains("src/a.ts"), "{answer}");
}

#[test]
fn an_unchanged_project_is_answered_while_two_others_wait() {
    ask_next_to_two_waiting_projects(false);
}

#[test]
fn an_edited_project_is_answered_while_two_others_wait() {
    ask_next_to_two_waiting_projects(true);
}

/// No project is scanned here. Two answers only wait for the memory program.
#[test]
fn a_project_is_answered_while_two_answers_wait_for_the_memory_program() {
    let cache = TempDir::new().expect("cache");
    let lab = TempDir::new().expect("lab");
    let (gate, called) = (lab.path().join("gate"), lab.path().join("called"));
    let program = lab.path().join("memory");
    let script = format!(
        "#!/bin/sh\necho call >> '{}'\ni=0\nwhile [ ! -e '{}' ] && [ $i -lt 600 ]; do sleep 0.1; i=$((i+1)); done\nexit 1\n",
        called.display(),
        gate.display()
    );
    fs::write(&program, script).expect("program");
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).expect("mode");

    let others = [project("one"), project("two")];
    let small = project("small");
    let env = [("LOCT_AICX_BINARY", program.to_str().expect("path"))];
    let args = ["--snapshot-cache-capacity", "4"];
    let mut client = Client::start_with_args(&small.path(), cache.path(), &env, &args);
    for (repo, name) in others.iter().zip(["one", "two"]).chain([(&small, "small")]) {
        let id = find(&mut client, &repo.path(), name);
        assert!(client.text(id).contains("src/a.ts"));
    }
    for repo in &others {
        post(
            &mut client,
            "context",
            &repo.path(),
            json!({"with_aicx": true}),
        );
    }
    let started = Instant::now();
    while fs::read_to_string(&called).map_or(0, |calls| calls.lines().count()) < 2 {
        assert!(started.elapsed() < ANSWER_DEADLINE, "{}", client.log());
        thread::sleep(Duration::from_millis(20));
    }
    // Less than the time limit of the memory program.
    let id = find(&mut client, &small.path(), "small");
    let answer = client.try_answer(id, Duration::from_secs(5));
    fs::write(&gate, "").expect("gate");
    let answer = answer.expect("an answer while the memory program still works");
    assert!(answer.to_string().contains("src/a.ts"), "{answer}");
}

/// Without Git there is no status to ask, so only the bytes can tell.
#[test]
fn an_edit_in_a_directory_without_git_is_in_the_next_answer() {
    let cache = TempDir::new().expect("cache");
    let directory = TempDir::new().expect("project");
    let root = directory.path().canonicalize().expect("path");
    fs::create_dir(root.join("src")).expect("src");
    let source = root.join("src/a.ts");
    fs::write(&source, "export function before() { return 1; }\n").expect("source");
    let mut client = Client::start(&root, cache.path());
    let ask = |client: &mut Client, name: &str| {
        let arguments = json!({"name": name, "force_no_git": true});
        let id = post(client, "find", &root, arguments);
        client.text(id)
    };
    assert!(ask(&mut client, "before").contains("src/a.ts"));
    fs::write(&source, "export function after() { return 1; }\n").expect("edit");
    let answer = ask(&mut client, "after");
    assert!(answer.contains("src/a.ts:1"), "{answer}");
}
