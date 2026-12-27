//! Independent contract for three CLI surfaces of the 0.17.5 integration:
//! the five runnable next commands of `loct context`, multi-root `loct tree`,
//! and the cold-scan notice that belongs on stderr only.
//!
//! Platform: Unix only. Commands are executed through `sh -c` with `loct`
//! symlinked into a temporary PATH directory.

#![cfg(unix)]

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::TempDir;

const LOCT: &str = env!("CARGO_BIN_EXE_loct");
const COLD_SCAN_NOTICE: &str = "running initial scan";

// --------------------------------------------------------------- fixtures

fn git(root: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(args)
        .current_dir(root)
        .status()
        .expect("git");
    assert!(status.success(), "git {args:?}");
}

fn commit_all(root: &Path) {
    git(root, &["add", "-A"]);
    git(
        root,
        &[
            "-c",
            "user.email=tests@example.invalid",
            "-c",
            "user.name=tests",
            "commit",
            "-q",
            "-m",
            "fixture",
        ],
    );
}

fn repo(files: &[(&str, &str)]) -> TempDir {
    let tmp = TempDir::new().expect("repo dir");
    git(tmp.path(), &["init", "-q"]);
    for (path, body) in files {
        let target = tmp.path().join(path);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(target, body).unwrap();
    }
    commit_all(tmp.path());
    tmp
}

fn context_repo() -> TempDir {
    repo(&[
        (
            "Cargo.toml",
            "[package]\nname = \"ctx\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        ),
        ("src/lib.rs", "pub mod a;\npub mod b;\n"),
        ("src/a.rs", "pub fn alpha() -> usize { crate::b::beta() }\n"),
        ("src/b.rs", "pub fn beta() -> usize { 1 }\n"),
    ])
}

/// A `loct` invocation with its own cache and nothing inherited that decides
/// where results go.
fn loct(cwd: &Path, cache: &Path, args: &[&str]) -> Output {
    Command::new(LOCT)
        .args(args)
        .current_dir(cwd)
        .env("HOME", cache)
        .env("LOCT_AICX_BINARY", "/usr/bin/false")
        .env("AICX_MCP_BINARY", "/usr/bin/false")
        .env("LOCT_CACHE_DIR", cache)
        .env("LOCT_OPEN_BROWSER", "0")
        .env_remove("LOCT_QUIET")
        .output()
        .expect("run loct")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn ok(output: &Output, what: &str) {
    assert!(
        output.status.success(),
        "{what} failed ({:?})\nstdout: {}\nstderr: {}",
        output.status.code(),
        text(&output.stdout),
        text(&output.stderr)
    );
}

// ----------------------------------------------------- context: 5 commands

fn json_commands(stdout: &[u8]) -> Vec<String> {
    let pack: Value = serde_json::from_slice(stdout)
        .unwrap_or_else(|error| panic!("context JSON ({error}): {}", text(stdout)));
    pack["action"]["next_safe_commands"]
        .as_array()
        .expect("next_safe_commands")
        .iter()
        .map(|command| command.as_str().expect("command").to_string())
        .collect()
}

/// Commands of the `### Next safe commands (grounded)` fenced block.
fn markdown_commands(markdown: &str) -> Vec<String> {
    let mut commands = Vec::new();
    let mut in_section = false;
    let mut in_fence = false;
    for line in markdown.lines() {
        if line.starts_with("### Next safe commands") {
            in_section = true;
        } else if in_section && line.starts_with("```") {
            if in_fence {
                break;
            }
            in_fence = true;
        } else if in_fence {
            commands.push(line.trim().to_string());
        }
    }
    commands
}

/// Commands of the `## Safe Next Commands` section of card 00.
fn card_commands(card: &str) -> Vec<String> {
    let mut commands = Vec::new();
    let mut in_section = false;
    for line in card.lines() {
        if line.starts_with("## Safe Next Commands") {
            in_section = true;
        } else if in_section && line.starts_with("## ") {
            break;
        } else if in_section && line.starts_with("loct ") {
            commands.push(line.split(" — ").next().unwrap().trim().to_string());
        }
    }
    commands
}

/// Run `command` the way an agent would: through a shell, `loct` resolved from
/// PATH, in the repository.
fn run_as_agent(command: &str, cwd: &Path, cache: &Path, shim: &Path) -> Output {
    let path = format!(
        "{}:{}",
        shim.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    Command::new("sh")
        .args(["-c", command])
        .current_dir(cwd)
        .env("PATH", path)
        .env("HOME", cache)
        .env("LOCT_AICX_BINARY", "/usr/bin/false")
        .env("AICX_MCP_BINARY", "/usr/bin/false")
        .env("LOCT_CACHE_DIR", cache)
        .env("LOCT_OPEN_BROWSER", "0")
        .output()
        .expect("run command")
}

fn shim_dir() -> TempDir {
    let dir = TempDir::new().unwrap();
    std::os::unix::fs::symlink(LOCT, dir.path().join("loct")).expect("loct shim");
    dir
}

fn assert_five_unique_loct_commands(commands: &[String], label: &str) {
    assert_eq!(commands.len(), 5, "{label}: {commands:?}");
    let unique: BTreeSet<&String> = commands.iter().collect();
    assert_eq!(unique.len(), 5, "{label}: duplicates in {commands:?}");
    for command in commands {
        assert!(command.starts_with("loct "), "{label}: {command}");
    }
}

fn assert_every_command_runs(commands: &[String], label: &str, cwd: &Path, cache: &Path) {
    let shim = shim_dir();
    for command in commands {
        let output = run_as_agent(command, cwd, cache, shim.path());
        assert!(
            output.status.success(),
            "{label}: `{command}` exited {:?}\nstderr: {}",
            output.status.code(),
            text(&output.stderr)
        );
    }
}

#[test]
fn context_json_offers_five_unique_commands_that_all_run() {
    let atlas = TempDir::new().unwrap();
    let atlas_arg = atlas.path().to_string_lossy().into_owned();
    let scenarios: Vec<(&str, Vec<&str>)> = vec![
        (
            "cold scan, whole repo",
            vec!["context", "--json", "--no-aicx"],
        ),
        (
            "two scope targets",
            vec![
                "context",
                "--json",
                "--no-aicx",
                "--scope",
                "path:src/a.rs",
                "--scope",
                "path:src/b.rs",
            ],
        ),
        (
            "single file",
            vec!["context", "--json", "--no-aicx", "--file", "src/a.rs"],
        ),
    ];
    for (label, mut args) in scenarios {
        let project = context_repo();
        let cache = TempDir::new().unwrap();
        args.extend(["--atlas-dir", &atlas_arg]);
        let output = loct(project.path(), cache.path(), &args);
        ok(&output, label);
        let commands = json_commands(&output.stdout);
        assert_five_unique_loct_commands(&commands, label);
        assert_every_command_runs(&commands, label, project.path(), cache.path());
    }
}

#[test]
fn context_of_a_repository_without_indexable_source_still_offers_five_runnable_commands() {
    let project = repo(&[("README.md", "# nothing to index\n")]);
    let cache = TempDir::new().unwrap();
    let atlas = TempDir::new().unwrap();
    let atlas_arg = atlas.path().to_string_lossy().into_owned();
    let output = loct(
        project.path(),
        cache.path(),
        &["context", "--json", "--no-aicx", "--atlas-dir", &atlas_arg],
    );
    ok(&output, "context without indexable source");
    let commands = json_commands(&output.stdout);
    assert_five_unique_loct_commands(&commands, "zero indexed files");
    assert_every_command_runs(
        &commands,
        "zero indexed files",
        project.path(),
        cache.path(),
    );
}

#[test]
fn context_without_snapshot_puts_scan_first_and_every_command_still_runs() {
    let project = context_repo();
    let cache = TempDir::new().unwrap();
    let atlas = TempDir::new().unwrap();
    let atlas_arg = atlas.path().to_string_lossy().into_owned();
    let output = loct(
        project.path(),
        cache.path(),
        &[
            "--no-scan",
            "context",
            "--json",
            "--no-aicx",
            "--atlas-dir",
            &atlas_arg,
        ],
    );
    ok(&output, "--no-scan context without a snapshot");
    let commands = json_commands(&output.stdout);
    assert_five_unique_loct_commands(&commands, "no snapshot");
    assert_eq!(commands[0], "loct scan", "{commands:?}");
    // Running them in order is the agent path: scan first makes the rest work.
    assert_every_command_runs(&commands, "no snapshot", project.path(), cache.path());

    // The same list reaches Markdown and card 00. Judge it on a cache that has
    // not been scanned by the commands above.
    let cold_cache = TempDir::new().unwrap();
    let markdown = loct(
        project.path(),
        cold_cache.path(),
        &[
            "--no-scan",
            "context",
            "--no-aicx",
            "--atlas-dir",
            &atlas_arg,
        ],
    );
    ok(&markdown, "markdown context");
    let shown = markdown_commands(&text(&markdown.stdout));
    assert_five_unique_loct_commands(&shown, "markdown");
    let card = fs::read_to_string(atlas.path().join("00-core-map.md")).expect("card 00");
    let on_card = card_commands(&card);
    assert_five_unique_loct_commands(&on_card, "card 00");
    assert_eq!(on_card, commands, "card 00 must list the pack's commands");
}

#[test]
fn context_markdown_and_card_list_the_same_five_runnable_commands_with_targets() {
    let project = context_repo();
    let cache = TempDir::new().unwrap();
    let atlas = TempDir::new().unwrap();
    let atlas_arg = atlas.path().to_string_lossy().into_owned();
    let markdown = loct(
        project.path(),
        cache.path(),
        &[
            "context",
            "--no-aicx",
            "--file",
            "src/a.rs",
            "--atlas-dir",
            &atlas_arg,
        ],
    );
    ok(&markdown, "markdown context");
    let shown = markdown_commands(&text(&markdown.stdout));
    assert_five_unique_loct_commands(&shown, "markdown with a target");
    assert!(
        shown.iter().any(|command| command.contains("src/a.rs")),
        "a targeted pack keeps its own target commands: {shown:?}"
    );
    let card = fs::read_to_string(atlas.path().join("00-core-map.md")).expect("card 00");
    assert_eq!(card_commands(&card), shown, "card 00 and Markdown agree");
    assert_every_command_runs(&shown, "markdown", project.path(), cache.path());
}

#[test]
fn context_never_turns_shell_metacharacters_in_paths_into_commands() {
    let project = repo(&[
        (
            "Cargo.toml",
            "[package]\nname = \"x\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        ),
        ("src/lib.rs", "pub fn base() {}\n"),
        ("src/semi;colon.rs", "pub fn semi() {}\n"),
        ("src/dollar$HOME.rs", "pub fn dollar() {}\n"),
    ]);
    let atlas = TempDir::new().unwrap();
    let atlas_arg = atlas.path().to_string_lossy().into_owned();
    for file in ["src/semi;colon.rs", "src/dollar$HOME.rs"] {
        let cache = TempDir::new().unwrap();
        let output = loct(
            project.path(),
            cache.path(),
            &[
                "context",
                "--json",
                "--no-aicx",
                "--file",
                file,
                "--atlas-dir",
                &atlas_arg,
            ],
        );
        ok(&output, file);
        let commands = json_commands(&output.stdout);
        assert_five_unique_loct_commands(&commands, file);
        assert!(commands.contains(&format!("loct slice '{file}'")));
        for command in &commands {
            let outside = command.replace(&format!("'{file}'"), "");
            assert!(
                !outside.contains(';') && !outside.contains('$') && !outside.contains(file),
                "{file}: repository text became shell syntax in `{command}`"
            );
        }
        assert_every_command_runs(&commands, file, project.path(), cache.path());
    }
}

/// A suggested command must run as written when the path holds a space, so a
/// shell never splits `src/has space.rs` in two.
#[test]
fn context_commands_for_a_path_with_a_space_run_as_written() {
    let project = repo(&[
        (
            "Cargo.toml",
            "[package]\nname = \"x\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        ),
        ("src/lib.rs", "pub fn base() {}\n"),
        ("src/has space.rs", "pub fn spaced() {}\n"),
    ]);
    let cache = TempDir::new().unwrap();
    let atlas = TempDir::new().unwrap();
    let atlas_arg = atlas.path().to_string_lossy().into_owned();
    let output = loct(
        project.path(),
        cache.path(),
        &[
            "context",
            "--json",
            "--no-aicx",
            "--file",
            "src/has space.rs",
            "--atlas-dir",
            &atlas_arg,
        ],
    );
    ok(&output, "context for a spaced path");
    let commands = json_commands(&output.stdout);
    assert_every_command_runs(&commands, "path with a space", project.path(), cache.path());
}

// ------------------------------------------------------------ tree: roots

fn two_root_tree() -> TempDir {
    repo(&[
        ("a/src/main.rs", "fn main() {}\n"),
        ("b/src/main.rs", "fn main() { let x = 1; }\n"),
    ])
}

fn same_file(printed: &str, expected: &Path) -> bool {
    Path::new(printed).canonicalize().ok() == expected.canonicalize().ok()
}

#[test]
fn tree_files_with_two_roots_prints_distinct_full_paths() {
    let project = two_root_tree();
    let cache = TempDir::new().unwrap();
    let output = loct(project.path(), cache.path(), &["tree", "a", "b", "--files"]);
    ok(&output, "tree a b --files");
    let stdout = text(&output.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 2, "{stdout}");
    assert_ne!(lines[0], lines[1], "the two main.rs must be told apart");
    assert!(
        same_file(lines[0], &project.path().join("a/src/main.rs")),
        "{stdout}"
    );
    assert!(
        same_file(lines[1], &project.path().join("b/src/main.rs")),
        "{stdout}"
    );
    for line in &lines {
        assert!(Path::new(line).is_file(), "printed path must exist: {line}");
    }
}

#[test]
fn tree_files_with_one_root_keeps_relative_paths() {
    let project = two_root_tree();
    let cache = TempDir::new().unwrap();
    let output = loct(project.path(), cache.path(), &["tree", "a", "--files"]);
    ok(&output, "tree a --files");
    assert_eq!(text(&output.stdout).trim_end(), "src/main.rs");
}

#[test]
fn tree_match_filters_the_path_inside_the_root_not_the_root_prefix() {
    let project = two_root_tree();
    let cache = TempDir::new().unwrap();
    let both = loct(
        project.path(),
        cache.path(),
        &["tree", "a", "b", "--files", "--match", "^src/main"],
    );
    ok(&both, "anchored match");
    assert_eq!(
        text(&both.stdout).lines().count(),
        2,
        "{}",
        text(&both.stdout)
    );
    // `a/src` is in every printed path but in no path inside a root.
    let none = loct(
        project.path(),
        cache.path(),
        &["tree", "a", "b", "--files", "--match", "a/src"],
    );
    ok(&none, "match on the root prefix");
    assert!(
        text(&none.stdout).trim().is_empty(),
        "the root prefix must not take part in --match: {}",
        text(&none.stdout)
    );
}

#[test]
fn tree_headings_and_summary_name_each_root_in_full() {
    let project = two_root_tree();
    let cache = TempDir::new().unwrap();
    for flags in [vec!["tree", "a", "b"], vec!["tree", "a", "b", "--summary"]] {
        let output = loct(project.path(), cache.path(), &flags);
        ok(&output, &format!("{flags:?}"));
        let stdout = text(&output.stdout);
        let headings: Vec<&str> = stdout
            .lines()
            .filter(|line| line.starts_with('/') && line.ends_with('/'))
            .collect();
        assert_eq!(headings.len(), 2, "{flags:?}: {stdout}");
        assert_ne!(headings[0], headings[1], "{flags:?}: {stdout}");
        assert!(same_file(
            headings[0].trim_end_matches('/'),
            &project.path().join("a")
        ));
        assert!(same_file(
            headings[1].trim_end_matches('/'),
            &project.path().join("b")
        ));
    }
    // One root keeps the short heading.
    let single = loct(project.path(), cache.path(), &["tree", "a", "--summary"]);
    ok(&single, "single root summary");
    assert!(
        text(&single.stdout).lines().next() == Some("a/"),
        "{}",
        text(&single.stdout)
    );
}

#[test]
fn tree_json_groups_entries_under_their_own_root() {
    let project = two_root_tree();
    let cache = TempDir::new().unwrap();
    let output = loct(project.path(), cache.path(), &["tree", "a", "b", "--json"]);
    ok(&output, "tree a b --json");
    let groups: Vec<Value> = serde_json::from_slice(&output.stdout).expect("JSON array");
    assert_eq!(groups.len(), 2);
    let roots: Vec<PathBuf> = groups
        .iter()
        .map(|group| PathBuf::from(group["root"].as_str().expect("root")))
        .collect();
    assert!(same_file(
        &roots[0].to_string_lossy(),
        &project.path().join("a")
    ));
    assert!(same_file(
        &roots[1].to_string_lossy(),
        &project.path().join("b")
    ));
    for group in &groups {
        let files: Vec<&str> = group["entries"]
            .as_array()
            .expect("entries")
            .iter()
            .filter(|entry| entry["type"] == "file")
            .filter_map(|entry| entry["path"].as_str())
            .collect();
        assert_eq!(files, vec!["src/main.rs"], "{group}");
    }
}

/// With `--files --json`, stdout is one JSON document without a plain list.
#[test]
fn tree_files_json_is_one_json_document() {
    let project = two_root_tree();
    let cache = TempDir::new().unwrap();
    let output = loct(
        project.path(),
        cache.path(),
        &["tree", "a", "--files", "--json"],
    );
    ok(&output, "tree a --files --json");
    serde_json::from_slice::<Value>(&output.stdout)
        .unwrap_or_else(|error| panic!("{error}: {}", text(&output.stdout)));
}

// -------------------------------------------------- cold scan notice: stderr

fn query_repo() -> TempDir {
    repo(&[
        (
            "Cargo.toml",
            "[package]\nname = \"q\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        ),
        (
            "src/lib.rs",
            "pub fn marker() -> &'static str { \"needle_cli\" }\n",
        ),
    ])
}

fn is_json(bytes: &[u8]) -> bool {
    serde_json::from_slice::<Value>(bytes).is_ok()
}

#[test]
fn cold_query_announces_the_scan_on_stderr_only_and_warm_query_is_silent() {
    let commands: Vec<(&str, Vec<&str>, bool)> = vec![
        (
            "find --literal --json",
            vec!["find", "--literal", "needle_cli", "--json"],
            true,
        ),
        (
            "find symbols --json",
            vec!["find", "marker", "--json"],
            true,
        ),
        (
            "find --literal text",
            vec!["find", "--literal", "needle_cli"],
            false,
        ),
        ("body --json", vec!["body", "marker", "--json"], true),
        (
            "occurrences --json",
            vec!["occurrences", "needle_cli", "--json"],
            true,
        ),
        (
            "query where-symbol --json",
            vec!["query", "where-symbol", "marker", "--json"],
            true,
        ),
        ("slice --json", vec!["slice", "src/lib.rs", "--json"], true),
    ];
    for (label, args, expects_json) in commands {
        let project = query_repo();
        let cache = TempDir::new().unwrap();

        let cold = loct(project.path(), cache.path(), &args);
        ok(&cold, label);
        let stderr = text(&cold.stderr);
        assert_eq!(
            stderr.matches(COLD_SCAN_NOTICE).count(),
            1,
            "{label}: the cold scan is announced once on stderr: {stderr:?}"
        );
        assert!(
            stderr
                .lines()
                .filter(|line| !line.trim().is_empty())
                .all(|line| line.contains(COLD_SCAN_NOTICE)),
            "{label}: stderr carries the notice and nothing else (no scan summary): {stderr:?}"
        );
        let stdout = text(&cold.stdout);
        for leak in [COLD_SCAN_NOTICE, "No snapshot found", "Scanned ", "[loct]"] {
            assert!(
                !stdout.contains(leak),
                "{label}: `{leak}` leaked into stdout"
            );
        }
        assert!(!stdout.trim().is_empty(), "{label}: empty result");
        assert_eq!(is_json(&cold.stdout), expects_json, "{label}: {stdout}");

        // The payload is identical once the notice is out of the way.
        let warm = loct(project.path(), cache.path(), &args);
        ok(&warm, label);
        assert!(
            text(&warm.stderr).trim().is_empty(),
            "{label}: warm query must be silent: {:?}",
            text(&warm.stderr)
        );
        assert_eq!(
            cold.stdout, warm.stdout,
            "{label}: cold and warm payloads differ"
        );
    }
}

#[test]
fn quiet_cold_query_is_silent_and_no_scan_refuses_without_polluting_stdout() {
    let project = query_repo();
    let cache = TempDir::new().unwrap();

    let refused = loct(
        project.path(),
        cache.path(),
        &["--no-scan", "find", "--literal", "needle_cli", "--json"],
    );
    assert!(
        !refused.status.success(),
        "--no-scan without a snapshot must fail"
    );
    assert!(refused.stdout.is_empty(), "{}", text(&refused.stdout));
    assert!(
        text(&refused.stderr).contains("--no-scan"),
        "{}",
        text(&refused.stderr)
    );

    let quiet = loct(
        project.path(),
        cache.path(),
        &["--quiet", "find", "--literal", "needle_cli", "--json"],
    );
    ok(&quiet, "--quiet cold query");
    assert!(
        text(&quiet.stderr).trim().is_empty(),
        "--quiet is explicit and must stay silent: {:?}",
        text(&quiet.stderr)
    );
    assert!(is_json(&quiet.stdout));

    // `--no-rescan` serves what exists; with a snapshot present it is silent.
    let no_rescan = loct(
        project.path(),
        cache.path(),
        &["--no-rescan", "find", "--literal", "needle_cli", "--json"],
    );
    ok(&no_rescan, "--no-rescan with a snapshot");
    assert!(is_json(&no_rescan.stdout));
    assert!(
        !text(&no_rescan.stderr).contains(COLD_SCAN_NOTICE),
        "{:?}",
        text(&no_rescan.stderr)
    );
}
