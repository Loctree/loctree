//! User-level contract for the AICX memory that `loct` attaches to its output.
//!
//! Every test runs the real `loct` program against fake `aicx` and `aicx-mcp`
//! executables on an isolated PATH, with its own HOME, AICX_HOME and cache.
//! Nothing here uses the library API: only environment variables, command-line
//! flags, JSON output and the manifests, so the transport code can be reshaped
//! freely underneath.
//!
//! The fakes write every request to a log. Results alone cannot prove that an
//! empty answer came from AICX rather than from Loctree itself; the log can.

use std::path::{Path, PathBuf};

fn workspace_root() -> Option<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent()?;
    // A packaged crate has no workspace above it.
    root.join("Cargo.lock")
        .is_file()
        .then(|| root.to_path_buf())
}

fn read_toml(path: &Path) -> toml::Table {
    std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
        .parse()
        .unwrap_or_else(|error| panic!("parse {}: {error}", path.display()))
}

/// Collect every way a manifest can name the `aicx` crate: any dependency
/// table at any depth (target-specific and workspace tables included), a
/// renamed dependency, and feature entries that switch it on.
fn aicx_references(at: &str, table: &toml::Table, found: &mut Vec<String>) {
    for (key, value) in table {
        let here = format!("{at}.{key}");
        let Some(inner) = value.as_table() else {
            continue;
        };
        if key.ends_with("dependencies") {
            for (name, spec) in inner {
                let package = spec
                    .get("package")
                    .and_then(toml::Value::as_str)
                    .unwrap_or(name);
                if package == "aicx" {
                    found.push(format!("{here}.{name}"));
                }
            }
        } else if key == "features" {
            for (feature, enables) in inner {
                for item in enables.as_array().into_iter().flatten() {
                    let item = item.as_str().unwrap_or_default();
                    if item == "dep:aicx" || item.starts_with("aicx/") || item.starts_with("aicx?/")
                    {
                        found.push(format!("{here}.{feature} -> {item}"));
                    }
                }
            }
        } else {
            aicx_references(&here, inner, found);
        }
    }
}

#[test]
fn no_workspace_manifest_depends_on_the_aicx_crate() {
    let mut manifests = vec![Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml")];
    if let Some(root) = workspace_root() {
        let workspace = read_toml(&root.join("Cargo.toml"));
        let members = workspace["workspace"]["members"]
            .as_array()
            .expect("workspace members");
        assert!(!members.is_empty());
        manifests = vec![root.join("Cargo.toml")];
        for member in members {
            manifests.push(
                root.join(member.as_str().expect("member"))
                    .join("Cargo.toml"),
            );
        }
    }

    let mut found = Vec::new();
    for manifest in &manifests {
        aicx_references(
            &manifest.display().to_string(),
            &read_toml(manifest),
            &mut found,
        );
    }
    assert!(
        found.is_empty(),
        "the aicx crate is still a dependency:\n{}",
        found.join("\n")
    );
}

#[test]
fn lock_file_does_not_contain_the_aicx_crate() {
    let Some(root) = workspace_root() else {
        return;
    };
    let lock = read_toml(&root.join("Cargo.lock"));
    let packages = lock["package"].as_array().expect("locked packages");
    let names: Vec<&str> = packages
        .iter()
        .filter_map(|package| package["name"].as_str())
        .collect();
    assert!(names.contains(&"loctree"), "unexpected lock file layout");
    assert!(
        !names.contains(&"aicx"),
        "Cargo.lock still resolves the aicx crate"
    );
}

#[cfg(unix)]
mod programs {
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::Output;
    use std::time::{Duration, Instant};

    use assert_cmd::Command;
    use assert_cmd::cargo::cargo_bin_cmd;
    use serde_json::{Value, json};
    use tempfile::TempDir;

    const PROJECT: &str = "acme/widgets";
    /// Shares its last part with [`PROJECT`], which makes "widgets" ambiguous.
    const NAMESAKE: &str = "example/widgets";
    const AMBIGUOUS: &str = "widgets";
    const UNKNOWN: &str = "acme/no-such-project";
    const SYSTEM_PATH: &str = "/usr/bin:/bin";

    /// Unset, spelled out, and the value kept for old configurations.
    const AUTOMATIC: [Option<&str>; 3] = [None, Some("auto"), Some("inprocess")];
    const EVERY_MODE: [Option<&str>; 5] = [
        None,
        Some("auto"),
        Some("inprocess"),
        Some("mcp"),
        Some("cli"),
    ];

    /// With the per-call limit set to one second, all attempts together end
    /// well before this. One call that ignored the setting would use the
    /// 15-second default and cross it.
    const CEILING: Duration = Duration::from_secs(15);

    /// How the fake `aicx` behaves.
    enum Cli {
        Answers(Value),
        Fails,
        PrintsGarbage,
        Hangs,
    }

    /// How the fake `aicx-mcp` behaves.
    enum Mcp {
        Answers(Value),
        PrintsGarbage,
        ExitsAtStart,
        RejectsCalls,
        ReportsToolError,
        HangsAtStart,
        HangsOnCall,
    }

    /// One isolated machine: a scanned repository, a home directory with a
    /// modern AICX layout, and a program directory that starts out empty.
    struct Machine {
        _dir: TempDir,
        root: PathBuf,
        /// The repository, relative to `root`.
        repo: &'static str,
    }

    /// Both programs find projects this way. A bare name shared by two projects
    /// is settled by the directory the program itself was started in, and only
    /// there: that is what made the answer depend on the caller's directory.
    const RESOLVE: &str = r#"
bucket= problem=
resolve() {
  case "$1" in
    acme/widgets | example/widgets | local/repo) bucket=$1 ;;
    repo) bucket=local/repo ;;
    widgets)
      case "$(pwd -P)/" in
        '@ROOT@/acme/widgets/'*) bucket=acme/widgets ;;
        *) problem=ambiguous ;;
      esac ;;
    *) problem=unknown ;;
  esac
}
"#;

    /// The messages of AICX 0.17.7; `@FILTER@` stands for the requested name.
    const UNKNOWN_MESSAGE: &str =
        "no project matches filter(s): \"@FILTER@\"\n  accepted forms (case-insensitive): ...";
    const AMBIGUOUS_MESSAGE: &str = "project filter \"widgets\" is ambiguous; candidates:\n  \
        - acme/widgets\n  - example/widgets\nUse one exact bucket with -p owner/repo.";

    fn write(path: &Path, content: &str) {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("create directory");
        std::fs::write(path, content).expect("write file");
    }

    fn row(kind: &str, summary: &str, session: &str) -> Value {
        json!({
            "kind": kind,
            "summary": summary,
            "project": PROJECT,
            "agent": "codex",
            "date": "2026-11-20",
            "timestamp": "2026-11-20T10:00:00Z",
            "session_id": session,
            "source_chunk": format!("/tmp/fixture/extracts/codex/{session}.md"),
        })
    }

    /// The rows of [`PROJECT`]. For another project the fakes put its name in
    /// place of this one, so rows of the wrong project are visible as such.
    fn rows(from: &str) -> Value {
        json!([
            row(
                "decision",
                &format!("{from}: widget totals stay integers in {PROJECT}"),
                "fixture-a"
            ),
            row(
                "intent",
                &format!("{from}: widget export of {PROJECT} needs a header"),
                "fixture-b"
            ),
        ])
    }

    impl Drop for Machine {
        fn drop(&mut self) {
            // Plain `loct context` leaves a detached refresh behind that may
            // still write here. A hanging fake ends once the programs are
            // gone; after that the rest can be removed.
            let _ = std::fs::remove_dir_all(self.root.join("bin"));
            let deadline = Instant::now() + Duration::from_secs(5);
            while std::fs::remove_dir_all(&self.root).is_err()
                && self.root.exists()
                && Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }

    impl Machine {
        /// A repository without a remote, in a folder called `repo`.
        fn new() -> Self {
            Self::build("repo", None)
        }

        /// A clone of [`PROJECT`] in a folder named after the repository.
        fn with_remote() -> Self {
            Self::build(
                "acme/widgets",
                Some("git@git.example.invalid:acme/widgets.git"),
            )
        }

        fn build(repo: &'static str, remote: Option<&str>) -> Self {
            for dir in SYSTEM_PATH.split(':') {
                for program in ["aicx", "aicx-mcp"] {
                    let path = Path::new(dir).join(program);
                    assert!(
                        !path.exists(),
                        "{} would leak into the isolated PATH",
                        path.display()
                    );
                }
            }
            let dir = tempfile::tempdir().expect("tempdir");
            let root = dir.path().canonicalize().expect("canonical tempdir");
            let machine = Self {
                _dir: dir,
                root,
                repo,
            };
            std::fs::create_dir_all(machine.root.join("bin")).expect("bin");
            // The layout of current releases: a catalog and extracts, no store.
            for file in ["catalog/fixture.json", "extracts/codex/fixture-a.md"] {
                write(&machine.aicx_home().join(file), "synthetic\n");
            }
            let repo = git2::Repository::init(machine.repo()).expect("git init");
            if let Some(url) = remote {
                repo.remote("origin", url).expect("add remote");
            }
            for body in ["1", "2"] {
                write(
                    &machine.repo().join("lib.rs"),
                    &format!("pub fn widget_total() -> u32 {{\n    {body}\n}}\n"),
                );
                let mut index = repo.index().expect("index");
                index.add_path(Path::new("lib.rs")).expect("stage");
                index.write().expect("write index");
                let tree = repo
                    .find_tree(index.write_tree().expect("write tree"))
                    .expect("tree");
                let author =
                    git2::Signature::now("Fixture", "fixture@example.invalid").expect("signature");
                let parent = repo.head().ok().and_then(|head| head.peel_to_commit().ok());
                let parents: Vec<&git2::Commit> = parent.iter().collect();
                repo.commit(Some("HEAD"), &author, &author, "fixture", &tree, &parents)
                    .expect("commit");
            }

            // Scan before any program is installed: the log then holds only
            // what the command under test asked for.
            machine.loct(None).arg("scan").assert().success();
            machine
        }

        fn repo(&self) -> PathBuf {
            self.root.join(self.repo)
        }

        /// A linked worktree whose folder is not named after the repository.
        fn worktree(&self) -> PathBuf {
            let path = self.root.join("review");
            git2::Repository::open(self.repo())
                .and_then(|repo| repo.worktree("review", &path, None).map(|_| ()))
                .expect("git worktree add");
            path
        }

        fn aicx_home(&self) -> PathBuf {
            self.root.join("home/.aicx")
        }

        fn install(&self, program: &str, script: &str) {
            let path = self.root.join("bin").join(program);
            write(&path, script);
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .expect("executable");
        }

        fn with_cli(self, cli: Cli) -> Self {
            let (hang_all, intents, search) = match cli {
                Cli::Answers(items) => {
                    write(&self.root.join("cli-intents.json"), &items.to_string());
                    write(
                        &self.root.join("cli-search.json"),
                        &search_answer(&items).to_string(),
                    );
                    ("", "answer cli-intents.json", "answer cli-search.json")
                }
                Cli::Fails => {
                    let fail = "echo 'Error: catalog unavailable' >&2; exit 1";
                    ("", fail, fail)
                }
                Cli::PrintsGarbage => ("", "echo 'not json {['", "echo 'not json {['"),
                Cli::Hangs => ("hang", ":", ":"),
            };
            write(
                &self.root.join("cli-unknown.txt"),
                &format!("Error: {UNKNOWN_MESSAGE}\n"),
            );
            write(
                &self.root.join("cli-ambiguous.txt"),
                &format!("Error: {AMBIGUOUS_MESSAGE}\n"),
            );
            // `aicx search` does not treat an unknown project as an error.
            write(
                &self.root.join("cli-search-unknown.json"),
                &json!({"results": 0, "scanned": 0, "total_sessions": 0, "items": []}).to_string(),
            );
            // A hanging program lasts as long as its machine does. The counter
            // only stops it from outliving a killed test run.
            let script = r#"#!/bin/sh
hang() {
  i=0
  while [ -e '@ROOT@/bin' ] && [ "$i" -lt 600 ]; do sleep 0.1; i=$((i + 1)); done
  exit 1
}
echo "cli $1" >> '@ROOT@/requests.log'
@HANG_ALL@
@RESOLVE@
answer() { sed "s,acme/widgets,$bucket,g" "@ROOT@/$1"; }
refuse() { sed "s,@FILTER@,$project," "@ROOT@/cli-$problem.txt" >&2; exit 1; }
project= previous=
for argument in "$@"; do
  case "$previous" in -p | --project) project=$argument ;; esac
  previous=$argument
done
case "$1" in
  --version) echo 'aicx 0.0.0-fixture'; exit ;;
  intents | search) ;;
  *) exit 2 ;;
esac
echo "$project" >> '@ROOT@/projects.log'
resolve "$project"
case "$1 $problem" in
  'intents ') @INTENTS@ ;;
  'search ') @SEARCH@ ;;
  'search unknown') cat '@ROOT@/cli-search-unknown.json' ;;
  *) refuse ;;
esac
"#
            .replace("@HANG_ALL@", hang_all)
            .replace("@INTENTS@", intents)
            .replace("@SEARCH@", search)
            .replace("@RESOLVE@", RESOLVE)
            .replace("@ROOT@", &self.root.display().to_string());
            self.install("aicx", &script);
            self
        }

        fn with_mcp(self, mcp: Mcp) -> Self {
            // Swallow requests and never reply. Output stays open, because a
            // closed pipe would look like a crash; the end of input ends it.
            const HANG: &str = "while IFS= read -r _; do :; done; exit 1";
            let text = |text: String, is_error: bool| {
                json!({"result": {
                    "content": [{"type": "text", "text": text}],
                    "isError": is_error,
                }})
            };
            let mut search = None;
            let (at_start, on_call, reply) = match mcp {
                Mcp::Answers(items) => {
                    search = Some(text(search_answer(&items).to_string(), false));
                    ("", "reply \"$tool\"", text(items.to_string(), false))
                }
                Mcp::PrintsGarbage => ("", "reply \"$tool\"", text("not json {[".into(), false)),
                Mcp::RejectsCalls => (
                    "",
                    "reply \"$tool\"",
                    json!({"error": {"code": -32603, "message": "catalog unavailable"}}),
                ),
                Mcp::ReportsToolError => (
                    "",
                    "reply \"$tool\"",
                    text("catalog unavailable".into(), true),
                ),
                Mcp::ExitsAtStart => ("exit 1", ":", Value::Null),
                Mcp::HangsAtStart => (HANG, ":", Value::Null),
                Mcp::HangsOnCall => ("", HANG, Value::Null),
            };
            self.write_reply("search", search.unwrap_or_else(|| reply.clone()));
            self.write_reply("intents", reply);
            self.write_reply(
                "initialize",
                json!({"result": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "aicx-mcp", "version": "0.0.0"},
                }}),
            );
            let tools: Vec<Value> = ["aicx_intents", "aicx_search", "aicx_steer"]
                .iter()
                .map(|name| json!({"name": name, "inputSchema": {"type": "object"}}))
                .collect();
            self.write_reply("tools", json!({"result": {"tools": tools}}));
            self.write_reply(
                "unknown",
                json!({"error": {
                    "code": -32602,
                    // Shorter than the CLI text: the help lines differ.
                    "message": "Project filter: no project matches filter(s): \
                                \"@FILTER@\"\n  accepted forms ...",
                    "data": {
                        "candidates": [],
                        "error": "project_not_found",
                        "filter": null,
                        "ok": false,
                    },
                }}),
            );
            self.write_reply(
                "ambiguous",
                json!({"error": {
                    "code": -32602,
                    "message": format!("Project filter: {AMBIGUOUS_MESSAGE}"),
                    "data": {
                        "candidates": [PROJECT, NAMESAKE],
                        "error": "ambiguous_project",
                        "filter": AMBIGUOUS,
                        "ok": false,
                    },
                }}),
            );

            let script = r#"#!/bin/sh
echo 'mcp start' >> '@ROOT@/requests.log'
@AT_START@
@RESOLVE@
reply() {
  sed -e "s/\"@ID@\"/$id/" -e "s,@FILTER@,$project," \
    -e "s,acme/widgets,${bucket:-acme/widgets},g" "@ROOT@/mcp-$1.json"
}
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*) reply initialize ;;
    *'"method":"tools/list"'*) reply tools ;;
    *'"method":"tools/call"'*)
      case "$line" in *aicx_search*) tool=search ;; *) tool=intents ;; esac
      echo "mcp $tool" >> '@ROOT@/requests.log'
      project=$(printf '%s' "$line" | sed -n 's/.*"project":"\([^"]*\)".*/\1/p')
      echo "$project" >> '@ROOT@/projects.log'
      bucket= problem=
      resolve "$project"
      case "$problem" in '') @ON_CALL@ ;; *) reply "$problem" ;; esac ;;
  esac
done
"#
            .replace("@AT_START@", at_start)
            .replace("@ON_CALL@", on_call)
            .replace("@RESOLVE@", RESOLVE)
            .replace("@ROOT@", &self.root.display().to_string());
            self.install("aicx-mcp", &script);
            self
        }

        /// One JSON-RPC message per line, with a placeholder for the request id.
        fn write_reply(&self, name: &str, mut body: Value) {
            if let Some(body) = body.as_object_mut() {
                body.insert("jsonrpc".into(), json!("2.0"));
                body.insert("id".into(), json!("@ID@"));
            }
            write(
                &self.root.join(format!("mcp-{name}.json")),
                &format!("{body}\n"),
            );
        }

        /// A chunk in the layout written by old AICX releases, dated today so
        /// that it falls inside the default memory window.
        fn with_legacy_store_rows(self) -> Self {
            let now = chrono::Utc::now();
            let day = now.format("%Y_%m%d");
            write(
                &self.aicx_home().join(format!(
                    "store/{PROJECT}/{day}/conversations/claude/{day}_claude_fixture-old_001.md"
                )),
                &format!(
                    "[project: {PROJECT} | agent: claude | date: {}]\n\n\
                     [signals]\nDecision:\n- decision: keep the legacy widget ledger\n[/signals]\n",
                    now.format("%Y-%m-%d")
                ),
            );
            self
        }

        /// `loct` with nothing inherited: overrides such as LOCT_AICX_BINARY
        /// from the calling shell would silently bypass the fakes on PATH.
        fn loct(&self, mode: Option<&str>) -> Command {
            let mut command = cargo_bin_cmd!("loct");
            command
                .env_clear()
                .env("PATH", format!("{}/bin:{SYSTEM_PATH}", self.root.display()))
                .env("HOME", self.root.join("home"))
                .env("AICX_HOME", self.aicx_home())
                .env("LOCT_CACHE_DIR", self.root.join("cache"))
                .env("LOCT_OPEN_BROWSER", "0")
                .current_dir(self.repo())
                // Only a backstop against a stuck suite; see CEILING.
                .timeout(Duration::from_secs(90));
            if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
                command.env("LLVM_PROFILE_FILE", profile);
            }
            if let Some(mode) = mode {
                command.env("LOCT_AICX_MODE", mode);
            }
            command
        }

        fn memory_from(&self, command: Command) -> Memory {
            self.memory_with(command, &["--aicx-project", PROJECT])
        }

        /// Without `--aicx-project`, `loct` has to name the project itself.
        fn memory_with(&self, mut command: Command, args: &[&str]) -> Memory {
            self.forget_requests();
            let output = command
                .args(["context", "--full", "--with-aicx"])
                .args(args)
                .output()
                .expect("run loct context");
            let pack: Value = serde_json::from_str(&stdout_of(&output)).expect("context JSON");
            let mut projects = self.log("projects.log");
            projects.sort_unstable();
            projects.dedup();
            Memory {
                entries: pack["memory"]["entries"]
                    .as_array()
                    .expect("memory.entries")
                    .clone(),
                diagnostic: pack["memory"]["diagnostic"].clone(),
                section: pack["memory"].to_string(),
                requests: self.log("requests.log"),
                projects,
            }
        }

        fn forget_requests(&self) {
            for log in ["requests.log", "projects.log"] {
                let _ = std::fs::remove_file(self.root.join(log));
            }
        }

        fn log(&self, name: &str) -> Vec<String> {
            std::fs::read_to_string(self.root.join(name))
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect()
        }

        /// The context card, with a one-second limit per AICX call.
        fn card(&self) -> Card {
            let mut command = self.loct(None);
            command.env("LOCT_AICX_TIMEOUT_SECS", "1");
            Card::new(&stdout_of(&card_output(command, PROJECT)))
        }

        /// Everything a person sees when asking for the memory of `project`:
        /// the card and the messages on standard error.
        fn spoken(&self, mode: Option<&str>, project: &str) -> String {
            let output = card_output(self.loct(mode), project);
            let said = String::from_utf8_lossy(&output.stderr).into_owned();
            stdout_of(&output) + &said
        }

        /// `loct find` and `loct diff` with memory, as JSON plus raw output.
        fn history(&self, mode: Option<&str>, command: &[&str]) -> (Value, Output) {
            self.history_of(PROJECT, mode, command)
        }

        fn history_of(
            &self,
            project: &str,
            mode: Option<&str>,
            command: &[&str],
        ) -> (Value, Output) {
            self.forget_requests();
            let output = self
                .loct(mode)
                .args(command)
                .args(["--with-aicx", "--aicx-project", project, "--json"])
                .output()
                .expect("run loct");
            let json = serde_json::from_slice(&output.stdout).unwrap_or(Value::Null);
            (json, output)
        }

        fn memory(&self, mode: Option<&str>) -> Memory {
            self.memory_from(self.loct(mode))
        }

        /// Same as [`Self::memory`] with a one-second limit per AICX call.
        fn memory_in_a_hurry(&self, mode: Option<&str>) -> (Memory, Duration) {
            let mut command = self.loct(mode);
            command.env("LOCT_AICX_TIMEOUT_SECS", "1");
            let started = Instant::now();
            let memory = self.memory_from(command);
            (memory, started.elapsed())
        }
    }

    const FIND: &[&str] = &["find", "widget_total"];
    const DIFF: &[&str] = &["diff", "--since", "HEAD~1"];

    fn card_output(mut command: Command, project: &str) -> Output {
        command
            .args(["context", "--with-aicx", "--aicx-project", project])
            .output()
            .expect("run loct context")
    }

    /// The search envelope that belongs to a set of intent rows.
    fn search_answer(intents: &Value) -> Value {
        if intents == &json!([]) {
            return json!({"results": 0, "scanned": 1, "total_sessions": 1, "items": []});
        }
        json!({"results": 1, "scanned": 1, "total_sessions": 1, "items": [{
            "session_id": "fixture-a",
            "project": PROJECT,
            "agent": "codex",
            "score": 90,
            "date": "2026-11-20",
            "excerpt_source": "matched_passage",
            "candidate_disposition": "supported",
            "path": "/tmp/fixture/extracts/codex/fixture-a.md",
            "matches": ["widget_total stays an integer"],
        }]})
    }

    fn stdout_of(output: &Output) -> String {
        assert!(
            output.status.success(),
            "loct failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    /// Lines of the context card that talk about AICX.
    #[derive(Debug, PartialEq)]
    struct Card(Vec<String>);

    impl Card {
        fn new(text: &str) -> Self {
            Self(
                text.lines()
                    .filter(|line| line.contains("AICX"))
                    .map(str::to_lowercase)
                    .collect(),
            )
        }

        fn says(&self, words: &[&str]) -> bool {
            self.0
                .iter()
                .any(|line| words.iter().any(|word| line.contains(word)))
        }

        /// The card may not read like the one shown after a real, empty answer.
        #[track_caller]
        fn assert_not_an_answer(&self, context: &str) {
            let answered = Machine::new()
                .with_mcp(Mcp::Answers(json!([])))
                .with_cli(Cli::Answers(json!([])))
                .card();
            assert_ne!(
                self, &answered,
                "{context}: same message as an empty answer"
            );
            assert!(
                !self.says(&["no memory to apply", "no in-scope rows"]),
                "{context}: presented as an answer: {self:#?}"
            );
        }
    }

    #[derive(Debug)]
    struct Memory {
        entries: Vec<Value>,
        diagnostic: Value,
        /// The whole `memory` section as text.
        section: String,
        requests: Vec<String>,
        /// Distinct project names that the programs were asked for.
        projects: Vec<String>,
    }

    impl Memory {
        /// Distinct texts: one row may be listed once per file in scope, which
        /// is a separate matter from where the rows came from.
        fn texts(&self) -> Vec<&str> {
            let mut texts: Vec<&str> = self
                .entries
                .iter()
                .map(|entry| entry["text"].as_str().expect("entry text"))
                .collect();
            texts.sort_unstable();
            texts.dedup();
            texts
        }

        /// The diagnostic fields that must not depend on the program that
        /// answered. Others, such as a transport name, may differ.
        fn outcome(&self) -> [&Value; 3] {
            [
                "skip_reason",
                "candidates_considered",
                "candidates_returned",
            ]
            .map(|field| &self.diagnostic[field])
        }

        fn position(&self, request: &str) -> Option<usize> {
            self.requests.iter().position(|seen| seen == request)
        }

        #[track_caller]
        fn assert_rows_from(&self, program: &str, context: &str) {
            let expected = rows(program);
            let mut expected: Vec<&str> = expected
                .as_array()
                .unwrap()
                .iter()
                .map(|row| row["summary"].as_str().unwrap())
                .collect();
            expected.sort_unstable();
            assert_eq!(
                self.texts(),
                expected,
                "{context}: expected the rows of {program}; diagnostic {}, requests {:?}",
                self.diagnostic,
                self.requests
            );
            assert_eq!(self.diagnostic["skip_reason"], "ok", "{context}");
        }

        /// AICX gave no answer, so none may be reported. The exact reason is
        /// left open; the three values that mean "AICX answered" are not.
        #[track_caller]
        fn assert_no_answer_claimed(&self, context: &str) {
            assert!(self.entries.is_empty(), "{context}: {:?}", self.entries);
            let reason = self.diagnostic["skip_reason"]
                .as_str()
                .unwrap_or_else(|| panic!("{context}: no skip_reason in {}", self.diagnostic));
            assert!(
                !["ok", "namespace_empty", "no_token_overlap"].contains(&reason),
                "{context}: AICX never answered, yet skip_reason is {reason:?}; requests {:?}",
                self.requests
            );
        }
    }

    // ---- the programs' answer reaches the user ----------------------------

    #[test]
    fn default_modes_return_the_same_memory_as_mcp_and_cli() {
        let machine = Machine::new()
            .with_mcp(Mcp::Answers(rows("aicx")))
            .with_cli(Cli::Answers(rows("aicx")));
        let by_mcp = machine.memory(Some("mcp"));
        let by_cli = machine.memory(Some("cli"));
        by_mcp.assert_rows_from("aicx", "mcp");
        assert_eq!(by_mcp.entries, by_cli.entries);
        assert_eq!(by_mcp.outcome(), by_cli.outcome());

        for mode in AUTOMATIC {
            let memory = machine.memory(mode);
            memory.assert_rows_from("aicx", &format!("mode {mode:?}"));
            assert_eq!(memory.entries, by_mcp.entries, "mode {mode:?}");
            assert_eq!(memory.outcome(), by_mcp.outcome(), "mode {mode:?}");
        }
    }

    #[test]
    fn automatic_modes_prefer_mcp_when_both_programs_answer() {
        let machine = Machine::new()
            .with_mcp(Mcp::Answers(rows("mcp")))
            .with_cli(Cli::Answers(rows("cli")));
        for mode in AUTOMATIC {
            machine
                .memory(mode)
                .assert_rows_from("mcp", &format!("mode {mode:?}"));
        }
    }

    #[test]
    fn forced_modes_ask_only_their_own_program() {
        let machine = Machine::new()
            .with_mcp(Mcp::Answers(rows("mcp")))
            .with_cli(Cli::Answers(rows("cli")));

        let by_mcp = machine.memory(Some("mcp"));
        by_mcp.assert_rows_from("mcp", "mcp");
        assert_eq!(by_mcp.position("cli intents"), None);

        let by_cli = machine.memory(Some("cli"));
        by_cli.assert_rows_from("cli", "cli");
        assert_eq!(by_cli.position("mcp start"), None);
    }

    #[test]
    fn forced_mcp_does_not_fall_back_to_the_cli() {
        let machine = Machine::new()
            .with_mcp(Mcp::RejectsCalls)
            .with_cli(Cli::Answers(rows("cli")));
        let memory = machine.memory(Some("mcp"));
        assert!(memory.entries.is_empty(), "{:?}", memory.entries);
        assert_eq!(memory.position("cli intents"), None);
    }

    #[test]
    fn automatic_modes_use_the_cli_after_mcp_fails() {
        for (failure, mcp) in [
            ("exits at start", Mcp::ExitsAtStart),
            ("rejects the call", Mcp::RejectsCalls),
            ("reports a tool error", Mcp::ReportsToolError),
        ] {
            let machine = Machine::new()
                .with_mcp(mcp)
                .with_cli(Cli::Answers(rows("cli")));
            for mode in AUTOMATIC {
                let context = format!("aicx-mcp {failure}, mode {mode:?}");
                let memory = machine.memory(mode);
                memory.assert_rows_from("cli", &context);
                let mcp = memory.position("mcp start");
                assert!(mcp.is_some(), "{context}: MCP was not tried");
                assert!(
                    mcp < memory.position("cli intents"),
                    "{context}: wrong order {:?}",
                    memory.requests
                );
            }
        }
    }

    #[test]
    fn automatic_modes_work_with_only_one_program_installed() {
        let only_cli = Machine::new().with_cli(Cli::Answers(rows("cli")));
        let only_mcp = Machine::new().with_mcp(Mcp::Answers(rows("mcp")));
        for mode in AUTOMATIC {
            only_cli
                .memory(mode)
                .assert_rows_from("cli", &format!("only aicx, mode {mode:?}"));
            only_mcp
                .memory(mode)
                .assert_rows_from("mcp", &format!("only aicx-mcp, mode {mode:?}"));
        }
    }

    /// "Malformed" is a failure to read, so it must not end the search for an
    /// answer the way a real empty list does.
    #[test]
    fn automatic_modes_use_the_cli_after_a_malformed_mcp_answer() {
        let machine = Machine::new()
            .with_mcp(Mcp::PrintsGarbage)
            .with_cli(Cli::Answers(rows("cli")));
        for mode in AUTOMATIC {
            machine
                .memory(mode)
                .assert_rows_from("cli", &format!("mode {mode:?}"));
        }
    }

    // ---- `loct find` and `loct diff` ask through a separate search call ----

    #[track_caller]
    fn assert_find_and_diff_have_history(machine: &Machine) {
        for command in [FIND, DIFF] {
            for mode in AUTOMATIC {
                let (json, output) = machine.history(mode, command);
                assert_eq!(
                    json["aicx_memory"]["accepted_decisions"][0]["session_id"],
                    "fixture-a",
                    "{command:?}, mode {mode:?}: {} {}",
                    json["aicx_status"],
                    String::from_utf8_lossy(&output.stderr)
                );
            }
        }
    }

    #[test]
    fn find_and_diff_attach_history_when_both_programs_answer() {
        assert_find_and_diff_have_history(
            &Machine::new()
                .with_mcp(Mcp::Answers(rows("mcp")))
                .with_cli(Cli::Answers(rows("cli"))),
        );
    }

    #[test]
    fn find_and_diff_keep_history_when_mcp_rejects_calls() {
        assert_find_and_diff_have_history(
            &Machine::new()
                .with_mcp(Mcp::RejectsCalls)
                .with_cli(Cli::Answers(rows("cli"))),
        );
    }

    #[test]
    fn find_and_diff_tell_unread_memory_from_an_empty_answer() {
        let empty = Machine::new()
            .with_mcp(Mcp::Answers(json!([])))
            .with_cli(Cli::Answers(json!([])));
        let missing = Machine::new();
        let failing = Machine::new()
            .with_mcp(Mcp::RejectsCalls)
            .with_cli(Cli::Fails);
        for command in [FIND, DIFF] {
            for mode in AUTOMATIC {
                let context = format!("{command:?}, mode {mode:?}");
                let (json, _) = empty.history(mode, command);
                assert_eq!(
                    json["aicx_memory"]["accepted_decisions"],
                    json!([]),
                    "{context}: an empty answer is still an answer"
                );
                for machine in [&missing, &failing] {
                    let (json, output) = machine.history(mode, command);
                    assert!(json["aicx_memory"].is_null(), "{context}: {json}");
                    // `find` reports beside its results, `diff` instead of them.
                    let said = format!("{json}{}", String::from_utf8_lossy(&output.stderr));
                    assert!(
                        said.contains("error_kind"),
                        "{context}: no typed reason: {said}"
                    );
                }
            }
        }
    }

    // ---- a leftover legacy store ------------------------------------------

    #[test]
    fn empty_legacy_store_does_not_mask_the_programs() {
        let machine = Machine::new()
            .with_mcp(Mcp::Answers(rows("mcp")))
            .with_cli(Cli::Answers(rows("cli")));
        std::fs::create_dir_all(machine.aicx_home().join("store")).expect("legacy store");
        for mode in AUTOMATIC {
            machine
                .memory(mode)
                .assert_rows_from("mcp", &format!("mode {mode:?}"));
        }
    }

    #[test]
    fn legacy_store_rows_do_not_replace_the_programs_answer() {
        let machine = Machine::new()
            .with_mcp(Mcp::Answers(rows("mcp")))
            .with_cli(Cli::Answers(rows("cli")))
            .with_legacy_store_rows();
        for mode in AUTOMATIC {
            machine
                .memory(mode)
                .assert_rows_from("mcp", &format!("mode {mode:?}"));
        }
    }

    #[test]
    fn legacy_store_rows_are_not_memory_without_the_programs() {
        let machine = Machine::new().with_legacy_store_rows();
        for mode in AUTOMATIC {
            machine
                .memory(mode)
                .assert_no_answer_claimed(&format!("mode {mode:?}"));
        }
    }

    // ---- "nothing there" and "nobody answered" are different --------------

    #[test]
    fn empty_namespace_is_reported_after_aicx_answered_with_zero_rows() {
        let machine = Machine::new()
            .with_mcp(Mcp::Answers(json!([])))
            .with_cli(Cli::Answers(json!([])));
        for mode in EVERY_MODE {
            let memory = machine.memory(mode);
            assert!(memory.entries.is_empty(), "mode {mode:?}");
            assert_eq!(
                memory.diagnostic["skip_reason"], "namespace_empty",
                "mode {mode:?}"
            );
            assert!(
                memory
                    .requests
                    .iter()
                    .any(|seen| seen.ends_with(" intents")),
                "mode {mode:?}: empty namespace reported without asking AICX: {:?}",
                memory.requests
            );
        }
        let card = machine.card();
        assert!(!card.0.is_empty(), "the card does not mention AICX");
        assert!(
            !card.says(&["unavailable", "timeout", "timed out"]),
            "a real answer is presented as a failure: {card:#?}"
        );
    }

    #[test]
    fn missing_aicx_is_not_an_empty_namespace() {
        let machine = Machine::new();
        for mode in AUTOMATIC {
            machine
                .memory(mode)
                .assert_no_answer_claimed(&format!("mode {mode:?}"));
        }
    }

    #[test]
    fn missing_aicx_is_not_an_empty_namespace_in_forced_modes() {
        let machine = Machine::new();
        for mode in ["mcp", "cli"] {
            machine.memory(Some(mode)).assert_no_answer_claimed(mode);
        }
    }

    #[test]
    fn failing_programs_are_not_an_empty_namespace() {
        for (failure, cli) in [
            ("exits with an error", Cli::Fails),
            ("prints garbage", Cli::PrintsGarbage),
        ] {
            let machine = Machine::new().with_mcp(Mcp::RejectsCalls).with_cli(cli);
            for mode in AUTOMATIC {
                machine
                    .memory(mode)
                    .assert_no_answer_claimed(&format!("aicx {failure}, mode {mode:?}"));
            }
        }
    }

    #[test]
    fn failing_programs_are_not_an_empty_namespace_in_forced_modes() {
        let machine = Machine::new()
            .with_mcp(Mcp::RejectsCalls)
            .with_cli(Cli::Fails);
        for mode in ["mcp", "cli"] {
            machine.memory(Some(mode)).assert_no_answer_claimed(mode);
        }
    }

    #[test]
    fn card_says_that_missing_aicx_is_unavailable() {
        let card = Machine::new().card();
        card.assert_not_an_answer("AICX not installed");
        assert!(
            card.says(&["unavailable", "not installed", "not found"]),
            "{card:#?}"
        );
    }

    #[test]
    fn card_does_not_present_a_failure_as_an_answer() {
        for (failure, cli) in [
            ("exits with an error", Cli::Fails),
            ("prints garbage", Cli::PrintsGarbage),
        ] {
            let machine = Machine::new().with_mcp(Mcp::RejectsCalls).with_cli(cli);
            machine
                .card()
                .assert_not_an_answer(&format!("aicx {failure}"));
        }
    }

    #[test]
    fn card_says_that_the_time_ran_out() {
        let card = Machine::new()
            .with_mcp(Mcp::HangsAtStart)
            .with_cli(Cli::Hangs)
            .card();
        card.assert_not_an_answer("both programs hang");
        assert!(card.says(&["timeout", "timed out"]), "{card:#?}");
    }

    // ---- the project does not depend on the current directory -------------

    /// The shared MCP server and editors run far away from the repository.
    fn working_directories(machine: &Machine) -> [PathBuf; 3] {
        [machine.repo(), machine.root.join("home"), "/".into()]
    }

    fn answering(machine: Machine) -> Machine {
        machine
            .with_mcp(Mcp::Answers(rows("aicx")))
            .with_cli(Cli::Answers(rows("aicx")))
    }

    fn memory_of_path(machine: &Machine, mode: Option<&str>, cwd: &Path, project: &Path) -> Memory {
        let mut command = machine.loct(mode);
        command.current_dir(cwd);
        machine.memory_with(command, &["--project", project.to_str().expect("UTF-8")])
    }

    #[test]
    fn memory_does_not_depend_on_the_current_directory() {
        let machine = answering(Machine::with_remote());
        for mode in EVERY_MODE {
            for cwd in working_directories(&machine) {
                memory_of_path(&machine, mode, &cwd, &machine.repo())
                    .assert_rows_from("aicx", &format!("mode {mode:?}, from {}", cwd.display()));
            }
        }
    }

    /// Inside the repository a bare folder name happens to work, because AICX
    /// settles it by directory. The request itself has to be unambiguous.
    #[test]
    fn the_git_remote_names_the_project() {
        let machine = answering(Machine::with_remote());
        for mode in EVERY_MODE {
            let memory = memory_of_path(&machine, mode, &machine.repo(), &machine.repo());
            assert_eq!(memory.projects, [PROJECT], "mode {mode:?}");
        }
    }

    #[test]
    fn a_worktree_with_another_folder_name_is_the_same_project() {
        let machine = answering(Machine::with_remote());
        let worktree = machine.worktree();
        for mode in EVERY_MODE {
            for cwd in [worktree.as_path(), Path::new("/")] {
                let context = format!("mode {mode:?}, from {}", cwd.display());
                let memory = memory_of_path(&machine, mode, cwd, &worktree);
                assert_eq!(memory.projects, [PROJECT], "{context}");
                memory.assert_rows_from("aicx", &context);
            }
        }
    }

    /// `find` already names the project by its remote; `context` has to agree.
    #[test]
    fn find_names_the_project_by_the_git_remote() {
        let machine = answering(Machine::with_remote());
        for cwd in [machine.repo(), machine.worktree()] {
            for mode in EVERY_MODE {
                machine.forget_requests();
                let output = machine
                    .loct(mode)
                    .current_dir(&cwd)
                    .args(FIND)
                    .args(["--with-aicx", "--json"])
                    .output()
                    .expect("run loct find");
                stdout_of(&output);
                let projects = machine.log("projects.log");
                assert!(
                    !projects.is_empty() && projects.iter().all(|project| project == PROJECT),
                    "mode {mode:?}, in {}: asked for {projects:?}",
                    cwd.display()
                );
            }
        }
    }

    #[test]
    fn without_a_remote_the_folder_names_the_project() {
        let machine = answering(Machine::new());
        for mode in EVERY_MODE {
            for cwd in working_directories(&machine) {
                let context = format!("mode {mode:?}, from {}", cwd.display());
                let memory = memory_of_path(&machine, mode, &cwd, &machine.repo());
                assert_eq!(memory.projects, ["repo"], "{context}");
                assert_eq!(memory.diagnostic["skip_reason"], "ok", "{context}");
            }
        }
    }

    #[test]
    fn a_remote_without_an_owner_uses_the_folder_name() {
        let machine = answering(Machine::build("repo", Some("git@host:widgets.git")));
        for mode in EVERY_MODE {
            for cwd in working_directories(&machine) {
                let context = format!("mode {mode:?}, from {}", cwd.display());
                let memory = memory_of_path(&machine, mode, &cwd, &machine.repo());
                assert_eq!(memory.projects, ["repo"], "{context}");
                assert_eq!(memory.diagnostic["skip_reason"], "ok", "{context}");
            }
        }
    }

    #[test]
    fn origin_names_the_project_even_when_another_remote_comes_first() {
        let machine = answering(Machine::new());
        let repo = git2::Repository::open(machine.repo()).expect("open repository");
        repo.remote("backup", "git@host:example/widgets.git")
            .expect("add backup");
        repo.remote("origin", "git@host:acme/widgets.git")
            .expect("add origin");
        let remotes = repo.remotes().expect("list remotes");
        assert_eq!(remotes.get(0).expect("decode remote name"), Some("backup"));
        for mode in EVERY_MODE {
            for cwd in working_directories(&machine) {
                let memory = memory_of_path(&machine, mode, &cwd, &machine.repo());
                assert_eq!(
                    memory.projects,
                    [PROJECT],
                    "mode {mode:?}, from {}",
                    cwd.display()
                );
            }
        }
    }

    #[test]
    fn an_explicit_project_beats_the_git_remote() {
        let machine = answering(Machine::with_remote());
        for mode in EVERY_MODE {
            let memory = machine.memory_with(machine.loct(mode), &["--aicx-project", NAMESAKE]);
            assert_eq!(memory.projects, [NAMESAKE], "mode {mode:?}");
            let texts = memory.texts();
            assert!(
                !texts.is_empty() && texts.iter().all(|text| text.contains(NAMESAKE)),
                "mode {mode:?}: {texts:?}"
            );
        }
    }

    /// A path without a folder name used to select the memory of one fixed
    /// project. What happens instead is left open; a stranger's memory is not.
    #[test]
    fn an_unnamed_path_does_not_select_a_fixed_project() {
        for machine in [Machine::new(), Machine::with_remote()] {
            let machine = answering(machine);
            for mode in EVERY_MODE {
                machine.forget_requests();
                machine
                    .loct(mode)
                    .args(["context", "--full", "--with-aicx", "--project", ""])
                    .output()
                    .expect("run loct context");
                let projects = machine.log("projects.log");
                assert!(
                    !projects.iter().any(|project| project == "loctree"),
                    "mode {mode:?}, {}: asked for {projects:?}",
                    machine.repo
                );
            }
        }
    }

    // ---- "unknown project" and "ambiguous project" ------------------------

    /// Machines and modes that together cover every way to get the answer.
    fn every_route() -> Vec<(Machine, &'static str, Vec<Option<&'static str>>)> {
        let only_cli = Machine::new().with_cli(Cli::Answers(rows("cli")));
        vec![
            (
                answering(Machine::new()),
                "both programs",
                EVERY_MODE.to_vec(),
            ),
            (only_cli, "only aicx", AUTOMATIC.to_vec()),
        ]
    }

    #[test]
    fn unknown_and_ambiguous_projects_have_their_own_reasons() {
        const TAKEN: [&str; 6] = [
            "ok",
            "aicx_unreachable",
            "timed_out",
            "namespace_empty",
            "no_token_overlap",
            "disabled_by_no_aicx",
        ];
        let mut seen = Vec::new();
        for (machine, installed, modes) in every_route() {
            for mode in modes {
                let reasons = [UNKNOWN, AMBIGUOUS].map(|project| {
                    let memory =
                        machine.memory_with(machine.loct(mode), &["--aicx-project", project]);
                    assert!(memory.entries.is_empty(), "{:?}", memory.entries);
                    memory.diagnostic["skip_reason"]
                        .as_str()
                        .expect("skip_reason")
                        .to_string()
                });
                seen.push((format!("{installed}, mode {mode:?}"), reasons));
            }
        }
        let (_, [unknown, ambiguous]) = &seen[0];
        assert!(
            unknown != ambiguous
                && !TAKEN.contains(&unknown.as_str())
                && !TAKEN.contains(&ambiguous.as_str()),
            "[unknown, ambiguous] need reasons of their own: {seen:#?}"
        );
        assert!(
            seen.iter().all(|(_, reasons)| reasons == &seen[0].1),
            "the reasons depend on the route: {seen:#?}"
        );
    }

    #[test]
    fn an_ambiguous_project_lists_its_candidates_in_json() {
        for (machine, installed, modes) in every_route() {
            for mode in modes {
                let memory =
                    machine.memory_with(machine.loct(mode), &["--aicx-project", AMBIGUOUS]);
                assert!(
                    [PROJECT, NAMESAKE]
                        .iter()
                        .all(|name| memory.section.contains(name)),
                    "{installed}, mode {mode:?}: {}",
                    memory.section
                );
            }
        }
    }

    impl Card {
        /// AICX has answered, so the text may not send the reader to look for
        /// a broken installation, nor claim a search that never happened.
        #[track_caller]
        fn assert_not_a_failure_or_an_answer(&self, context: &str) {
            assert!(
                !self.says(&[
                    "aicx unavailable",
                    "aicx memory unavailable",
                    "no transport reachable",
                    "check `aicx",
                    "check that `aicx",
                    "timed out",
                    "timeout",
                    "no memory to apply",
                    "no in-scope rows",
                ]),
                "{context}: {self:#?}"
            );
        }
    }

    #[test]
    fn text_for_an_unknown_project_does_not_blame_the_installation() {
        let empty = Machine::new()
            .with_mcp(Mcp::Answers(json!([])))
            .with_cli(Cli::Answers(json!([])));
        let empty = Card::new(&empty.spoken(None, PROJECT));
        for (machine, installed, modes) in every_route() {
            for mode in modes {
                let context = format!("{installed}, mode {mode:?}");
                let about_aicx = Card::new(&machine.spoken(mode, UNKNOWN));
                about_aicx.assert_not_a_failure_or_an_answer(&context);
                assert_ne!(about_aicx, empty, "{context}: reads like an empty answer");
            }
        }
    }

    #[test]
    fn text_for_an_ambiguous_project_offers_the_candidates() {
        for (machine, installed, modes) in every_route() {
            for mode in modes {
                let context = format!("{installed}, mode {mode:?}");
                let said = machine.spoken(mode, AMBIGUOUS);
                let about_aicx = Card::new(&said);
                for needed in [PROJECT, NAMESAKE, "--aicx-project"] {
                    assert!(
                        said.contains(needed),
                        "{context}: no {needed:?} in the text; about AICX: {about_aicx:#?}"
                    );
                }
                about_aicx.assert_not_a_failure_or_an_answer(&context);
            }
        }
    }

    /// MCP has answered, so a second program could only repeat the answer or
    /// contradict it.
    #[test]
    fn context_does_not_ask_the_cli_after_a_definite_mcp_answer() {
        let machine = answering(Machine::new());
        for project in [UNKNOWN, AMBIGUOUS] {
            for mode in AUTOMATIC {
                let memory = machine.memory_with(machine.loct(mode), &["--aicx-project", project]);
                assert!(memory.position("mcp intents").is_some(), "{memory:?}");
                assert_eq!(
                    memory.position("cli intents"),
                    None,
                    "{project}, mode {mode:?}: {:?}",
                    memory.requests
                );
            }
        }
    }

    #[test]
    fn find_and_diff_do_not_ask_the_cli_after_a_definite_mcp_answer() {
        let machine = answering(Machine::new());
        for project in [UNKNOWN, AMBIGUOUS] {
            for mode in AUTOMATIC {
                for command in [FIND, DIFF] {
                    machine.history_of(project, mode, command);
                    let requests = machine.log("requests.log");
                    let context = format!("{command:?}, {project}, mode {mode:?}: {requests:?}");
                    let asked = |request: &str| requests.iter().any(|seen| seen == request);
                    assert!(asked("mcp search"), "{context}");
                    assert!(!asked("cli search"), "{context}");
                }
            }
        }
    }

    // ---- the same two answers in `loct find` and `loct diff` --------------

    /// `find` reports beside its results, `diff` instead of them.
    #[track_caller]
    fn assert_history_reports(project: &str, kind: &str, details: &[&str]) {
        let mut wrong = Vec::new();
        for (machine, installed, modes) in every_route() {
            for mode in modes {
                for command in [FIND, DIFF] {
                    let (json, _) = machine.history_of(project, mode, command);
                    let said = json.to_string();
                    let typed = said.contains(&format!("\"error_kind\":\"{kind}\""));
                    if !typed || !details.iter().all(|detail| said.contains(detail)) {
                        let status = json.get("aicx_status").unwrap_or(&json);
                        wrong.push(format!(
                            "{installed}, mode {mode:?}, {}: {status}",
                            command[0]
                        ));
                    }
                }
            }
        }
        assert!(
            wrong.is_empty(),
            "expected {kind} with {details:?}:\n{}",
            wrong.join("\n")
        );
    }

    #[test]
    fn find_and_diff_recognise_an_unknown_project() {
        assert_history_reports(UNKNOWN, "project_not_found", &[UNKNOWN]);
    }

    #[test]
    fn find_and_diff_recognise_an_ambiguous_project() {
        assert_history_reports(AMBIGUOUS, "ambiguous_project", &[PROJECT, NAMESAKE]);
    }

    /// `aicx search` answers both cases with zero results and exit code 0;
    /// only `total_sessions` tells them apart.
    #[test]
    fn a_known_project_without_hits_is_not_an_unknown_project() {
        let machine = Machine::new()
            .with_mcp(Mcp::Answers(json!([])))
            .with_cli(Cli::Answers(json!([])));
        for mode in EVERY_MODE {
            for command in [FIND, DIFF] {
                let (json, _) = machine.history(mode, command);
                assert_eq!(
                    json["aicx_memory"]["accepted_decisions"],
                    json!([]),
                    "{command:?}, mode {mode:?}: {json}"
                );
            }
        }
    }

    /// Field names used before AICX 0.17.7.
    #[test]
    fn find_and_diff_still_accept_the_older_field_names() {
        let machine = answering(Machine::new());
        for (project, reply, data) in [
            (
                UNKNOWN,
                "unknown",
                json!({"error_kind": "project_not_found", "requested_project": UNKNOWN,
                       "message": "no project matches"}),
            ),
            (
                AMBIGUOUS,
                "ambiguous",
                json!({"error_kind": "ambiguous_project", "requested_project": AMBIGUOUS,
                       "candidates": [PROJECT, NAMESAKE], "message": "several projects match"}),
            ),
        ] {
            let kind = data["error_kind"].clone();
            machine.write_reply(
                reply,
                json!({"error": {"code": -32602, "message": "Project filter", "data": data}}),
            );
            for command in [FIND, DIFF] {
                let (json, _) = machine.history_of(project, Some("mcp"), command);
                assert!(
                    json.to_string().contains(&format!("\"error_kind\":{kind}")),
                    "{command:?}, {project}: {json}"
                );
            }
        }
    }

    // ---- plain `loct context` and its help --------------------------------

    /// Plain `loct context` reads the overlay cache; only `--with-aicx` asks
    /// for intents. The help text has to follow that, not the reverse.
    #[test]
    fn plain_context_does_not_ask_for_intents() {
        let machine = Machine::new()
            .with_mcp(Mcp::Answers(rows("mcp")))
            .with_cli(Cli::Answers(rows("cli")));
        let output = machine
            .loct(None)
            .args(["context", "--full"])
            .output()
            .expect("run loct context");
        stdout_of(&output);
        let requests =
            std::fs::read_to_string(machine.root.join("requests.log")).unwrap_or_default();
        assert!(!requests.contains(" intents"), "{requests}");
    }

    #[test]
    fn help_does_not_call_with_aicx_the_default() {
        let machine = Machine::new();
        let output = machine
            .loct(None)
            .args(["context", "--help"])
            .output()
            .expect("run loct context --help");
        let help = stdout_of(&output);
        // The option line plus its continuation lines.
        let mut lines = help
            .lines()
            .skip_while(|line| !line.trim_start().starts_with("--with-aicx"));
        let mut entry = lines.next().expect("--with-aicx in help").to_lowercase();
        for line in
            lines.take_while(|line| !line.trim().is_empty() && !line.trim_start().starts_with('-'))
        {
            entry.push(' ');
            entry.push_str(&line.trim().to_lowercase());
        }
        let claim = entry
            .replace("not the default", "")
            .replace("not by default", "")
            .replace("off by default", "");
        assert!(!claim.contains("default"), "{entry}");
    }

    #[test]
    fn plain_context_does_not_promise_a_refresh_without_aicx() {
        let machine = Machine::new();
        let output = machine
            .loct(None)
            .arg("context")
            .output()
            .expect("run loct context");
        let text = stdout_of(&output);
        assert!(text.contains("Where You Are"), "no context card:\n{text}");
        assert!(
            !text.contains("refresh in progress"),
            "nothing can refresh the memory without AICX:\n{text}"
        );
    }

    // ---- hanging programs --------------------------------------------------

    #[test]
    fn hanging_programs_stay_within_the_time_budget() {
        let machine = Machine::new()
            .with_mcp(Mcp::HangsAtStart)
            .with_cli(Cli::Hangs);
        for mode in EVERY_MODE {
            let (memory, elapsed) = machine.memory_in_a_hurry(mode);
            assert!(elapsed < CEILING, "mode {mode:?} took {elapsed:?}");
            memory.assert_no_answer_claimed(&format!("mode {mode:?}"));
            assert_eq!(
                memory.diagnostic["skip_reason"], "timed_out",
                "mode {mode:?}"
            );
        }
    }

    #[test]
    fn hanging_mcp_leaves_time_for_the_cli() {
        for (failure, mcp) in [
            ("at start", Mcp::HangsAtStart),
            ("on the call", Mcp::HangsOnCall),
        ] {
            let machine = Machine::new()
                .with_mcp(mcp)
                .with_cli(Cli::Answers(rows("cli")));
            for mode in AUTOMATIC {
                let context = format!("aicx-mcp hangs {failure}, mode {mode:?}");
                let (memory, elapsed) = machine.memory_in_a_hurry(mode);
                assert!(elapsed < CEILING, "{context} took {elapsed:?}");
                memory.assert_rows_from("cli", &context);
            }
        }
    }

    #[test]
    fn plain_context_does_not_wait_for_hanging_programs() {
        let machine = Machine::new()
            .with_mcp(Mcp::HangsAtStart)
            .with_cli(Cli::Hangs);
        let started = Instant::now();
        let output = machine
            .loct(None)
            .arg("context")
            .output()
            .expect("run loct context");
        let elapsed = started.elapsed();
        stdout_of(&output);
        assert!(elapsed < CEILING, "took {elapsed:?}");
    }
}
