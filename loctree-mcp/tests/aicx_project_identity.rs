//! The shared MCP server runs with `/` as its working directory, far from the
//! repositories it is asked about. The memory in its `context` answer must
//! belong to the requested repository all the same.
//!
//! The test starts the real `loctree-mcp` program with fake `aicx` and
//! `aicx-mcp` executables on an isolated PATH, and its own home and cache.

#![cfg(unix)]

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const SYSTEM_PATH: &str = "/usr/bin:/bin";

/// Generous for a debug build on a busy machine, finite so a hang fails.
const DEADLINE: Duration = Duration::from_secs(120);

/// Like AICX, both programs settle the bare name "widgets", which two projects
/// share, by the directory they were started in, and refuse it anywhere else.
const RESOLVE: &str = r#"#!/bin/sh
bucket=
resolve() {
  echo "$1" >> '@ROOT@/projects.log'
  case "$1" in
    acme/widgets) bucket=$1 ;;
    widgets) case "$(pwd -P)/" in '@ROOT@/acme/widgets/'*) bucket=acme/widgets ;; esac ;;
  esac
}
"#;

const CLI: &str = r#"
[ "$1" = intents ] || exit 2
project= previous=
for argument in "$@"; do
  case "$previous" in -p | --project) project=$argument ;; esac
  previous=$argument
done
resolve "$project"
[ -n "$bucket" ] && exec cat '@ROOT@/rows.json'
cat >&2 <<'END'
Error: project filter "widgets" is ambiguous; candidates:
  - acme/widgets
  - example/widgets
Use one exact bucket with -p owner/repo.
END
exit 1
"#;

const MCP: &str = r#"
reply() { sed "s/\"@ID@\"/$id/" "@ROOT@/$1.json"; }
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*) reply initialize ;;
    *'"method":"tools/list"'*) reply tools ;;
    *'"method":"tools/call"'*)
      bucket=
      resolve "$(printf '%s' "$line" | sed -n 's/.*"project":"\([^"]*\)".*/\1/p')"
      if [ -n "$bucket" ]; then reply answer; else reply ambiguous; fi ;;
  esac
done
"#;

fn git(directory: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(["-c", "user.name=fixture"])
        .args(["-c", "user.email=fixture@example.invalid"])
        .args(["-c", "commit.gpgsign=false", "-c", "core.hooksPath="])
        .args(args)
        .current_dir(directory)
        .status()
        .expect("run git");
    assert!(status.success(), "git {args:?}");
}

fn install_programs(root: &Path) {
    let rows = json!([{
        "kind": "decision",
        "summary": "widget totals stay integers",
        "project": "acme/widgets",
        "agent": "codex",
        "date": "2026-11-20",
        "timestamp": "2026-11-20T10:00:00Z",
        "session_id": "fixture-a",
        "source_chunk": "/tmp/fixture/extracts/codex/fixture-a.md",
    }])
    .to_string();
    std::fs::write(root.join("rows.json"), &rows).expect("write rows");
    let replies = [
        (
            "initialize",
            json!({"jsonrpc": "2.0", "id": "@ID@", "result": {
                "protocolVersion": "2024-11-05",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "aicx-mcp", "version": "0.0.0"},
            }}),
        ),
        (
            "tools",
            json!({"jsonrpc": "2.0", "id": "@ID@", "result": {"tools": [
                {"name": "aicx_intents", "inputSchema": {"type": "object"}},
                {"name": "aicx_search", "inputSchema": {"type": "object"}},
                {"name": "aicx_steer", "inputSchema": {"type": "object"}},
            ]}}),
        ),
        (
            "answer",
            json!({"jsonrpc": "2.0", "id": "@ID@", "result": {
                "content": [{"type": "text", "text": rows}],
                "isError": false,
            }}),
        ),
        (
            "ambiguous",
            json!({"jsonrpc": "2.0", "id": "@ID@", "error": {
                "code": -32602,
                "message": "Project filter: project filter \"widgets\" is ambiguous; \
                            candidates:\n  - acme/widgets\n  - example/widgets\n\
                            Use one exact bucket with -p owner/repo.",
                "data": {
                    "candidates": ["acme/widgets", "example/widgets"],
                    "error": "ambiguous_project",
                    "filter": "widgets",
                    "ok": false,
                },
            }}),
        ),
    ];
    for (name, reply) in replies {
        std::fs::write(root.join(format!("{name}.json")), format!("{reply}\n"))
            .expect("write reply");
    }
    std::fs::create_dir_all(root.join("bin")).expect("bin");
    for (name, body) in [("aicx", CLI), ("aicx-mcp", MCP)] {
        let path = root.join("bin").join(name);
        let script = format!("{RESOLVE}{body}").replace("@ROOT@", &root.display().to_string());
        std::fs::write(&path, script).expect("write program");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("executable");
    }
}

/// Start the server in `cwd`, ask for the context of `project`, and stop it.
fn context_from(root: &Path, cwd: &Path, project: &Path) -> Value {
    let mut command = Command::new(env!("CARGO_BIN_EXE_loctree-mcp"));
    command
        .env_clear()
        .env("PATH", format!("{}/bin:{SYSTEM_PATH}", root.display()))
        .env("HOME", root.join("home"))
        .env("AICX_HOME", root.join("home/.aicx"))
        .env("LOCT_CACHE_DIR", root.join("cache"))
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
        command.env("LLVM_PROFILE_FILE", profile);
    }
    let mut server = command.spawn().expect("spawn loctree-mcp");
    let mut stdin = server.stdin.take().expect("stdin");
    let stdout = BufReader::new(server.stdout.take().expect("stdout"));
    let (sender, answers) = mpsc::channel();
    std::thread::spawn(move || {
        for line in stdout.lines().map_while(Result::ok) {
            let Ok(message) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if sender.send(message).is_err() {
                return;
            }
        }
    });
    for message in [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "project-identity", "version": "0.0.1"},
        }}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
            "name": "context",
            "arguments": {"project": project, "with_aicx": true, "format": "json"},
        }}),
    ] {
        // A server that has already stopped is reported by the missing answer.
        let _ = writeln!(stdin, "{message}");
    }
    let _ = stdin.flush();

    let deadline = Instant::now() + DEADLINE;
    let answer = loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match answers.recv_timeout(left) {
            Ok(message) if message["id"] == 2 => break Some(message),
            Ok(_) => {}
            Err(_) => break None,
        }
    };
    let _ = server.kill();
    let _ = server.wait();
    let answer = answer.expect("no answer from loctree-mcp");
    let text = answer["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("no text in {answer}"));
    serde_json::from_str(text).unwrap_or_else(|error| panic!("{error}: {text}"))
}

#[test]
fn context_memory_does_not_depend_on_the_servers_working_directory() {
    let directory = tempfile::tempdir().expect("tempdir");
    let root = directory.path().canonicalize().expect("canonical tempdir");
    let project = root.join("acme/widgets");
    std::fs::create_dir_all(root.join("home")).expect("home");
    std::fs::create_dir_all(&project).expect("project");
    std::fs::write(project.join("lib.rs"), "pub fn widget_total() {}\n").expect("source");
    git(&project, &["init", "-q"]);
    let origin = "git@git.example.invalid:acme/widgets.git";
    git(&project, &["remote", "add", "origin", origin]);
    git(&project, &["add", "lib.rs"]);
    git(&project, &["commit", "-q", "-m", "fixture"]);
    install_programs(&root);

    // The repository comes first: it proves that the setup can answer at all.
    for cwd in [project.as_path(), Path::new("/")] {
        let _ = std::fs::remove_file(root.join("projects.log"));
        let context = context_from(&root, cwd, &project);
        let asked = std::fs::read_to_string(root.join("projects.log")).unwrap_or_default();
        let memory = &context["data"]["memory"];
        let entries = memory["entries"]
            .as_array()
            .unwrap_or_else(|| panic!("no memory.entries in {context}"));
        assert!(
            !entries.is_empty()
                && entries
                    .iter()
                    .all(|entry| entry["text"] == "widget totals stay integers"),
            "server started in {}: asked for {:?}, got {memory}",
            cwd.display(),
            asked.lines().collect::<Vec<_>>()
        );
    }
}
