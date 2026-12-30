//! Independent acceptance tests for 0.17.9: the language server shows only
//! the atlas that Loctree wrote to its own cache, and it starts after an
//! upgrade.
//!
//! Every test drives the real `loctree-lsp` program over stdio on a synthetic
//! checkout with a temporary home directory and cache.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;

/// Upper bound for a hung server. It never decides whether a test passes.
const DEADLINE: Duration = Duration::from_secs(60);
const TITLE: &str = "TITLE-KEPT-IN-THE-PROJECT";

struct Server {
    child: Child,
    stdin: ChildStdin,
    messages: mpsc::Receiver<Value>,
    next_id: u64,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn read_message(reader: &mut impl BufRead) -> Option<Value> {
    let mut length = 0;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            return None;
        }
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some(value) = line.strip_prefix("Content-Length:") {
            length = value.trim().parse().ok()?;
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).ok()?;
    serde_json::from_slice(&body).ok()
}

impl Server {
    fn start(root: &Path, home: &Path) -> Self {
        Self::start_with(root, home, false)
    }

    fn start_with(root: &Path, home: &Path, watcher: bool) -> Self {
        let program = std::env::var_os("LOCTREE_LSP_ACCEPTANCE_BIN")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_loctree-lsp")));
        let mut command = Command::new(program);
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("LOCT_") {
                command.env_remove(key);
            }
        }
        let mut child = command
            .arg("--stdio")
            .arg("--root")
            .arg(root)
            .current_dir(root)
            .env("HOME", home)
            .env("LOCT_CACHE_DIR", home.join("cache"))
            .env("LOCT_ALLOW_NON_GIT_ROOT", "1")
            .env("LOCT_NO_GITIGNORE", "1")
            .env("LOCT_OPEN_BROWSER", "0")
            .env("LOCT_AICX_BINARY", "/usr/bin/false")
            .env("AICX_MCP_BINARY", "/usr/bin/false")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("start loctree-lsp");
        let stdin = child.stdin.take().expect("stdin");
        let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));
        let (sender, messages) = mpsc::channel();
        std::thread::spawn(move || {
            while let Some(message) = read_message(&mut stdout) {
                if sender.send(message).is_err() {
                    break;
                }
            }
        });
        let mut server = Self {
            child,
            stdin,
            messages,
            next_id: 0,
        };
        server.call(
            "initialize",
            json!({
                "rootUri": format!("file://{}", root.display()),
                "capabilities": {},
                "initializationOptions": {
                    "loctree.watcher.enabled": watcher,
                    // The default mode follows published indexes only.
                    "loctree.watcher.calm": false,
                    "loctree.workspaces.maxDepth": 0
                }
            }),
        );
        server.write(&json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}));
        let started = Instant::now();
        while server.call("loctree/find", json!({"query": "deadOne"}))["error"]["code"] == -32001 {
            assert!(started.elapsed() < DEADLINE, "the server made no snapshot");
            std::thread::sleep(Duration::from_millis(100));
        }
        server
    }

    fn write(&mut self, message: &Value) {
        let body = message.to_string();
        write!(self.stdin, "Content-Length: {}\r\n\r\n{body}", body.len()).expect("write");
        self.stdin.flush().expect("flush");
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.write(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        let until = Instant::now() + DEADLINE;
        loop {
            let left = until.saturating_duration_since(Instant::now());
            let message = self
                .messages
                .recv_timeout(left)
                .unwrap_or_else(|error| panic!("no answer to {method}: {error}"));
            // A request from the server can carry the same id.
            if message["id"] == id && message.get("method").is_none() {
                return message;
            }
        }
    }
}

/// A project, and a home directory next to it.
fn project() -> (TempDir, PathBuf, PathBuf) {
    let dir = TempDir::new().expect("lab");
    let base = dir.path().canonicalize().expect("canonical lab");
    let (root, home) = (base.join("project"), base.join("home"));
    fs::create_dir_all(root.join("src")).expect("project");
    fs::create_dir(&home).expect("home");
    fs::write(
        root.join("src/a.ts"),
        "export function deadOne() { return 2; }\n",
    )
    .expect("source");
    (dir, root, home)
}

/// A complete atlas in the project directory, with one card.
fn add_project_atlas(root: &Path) -> PathBuf {
    let atlas = root.join(".loctree/context-atlas");
    fs::create_dir_all(&atlas).expect("atlas");
    let card = atlas.join("00-core-map.md");
    fs::write(&card, format!("# {TITLE}\n")).expect("card");
    let manifest = json!({
        "atlas_dir": atlas,
        "manifest": atlas.join("manifest.md"),
        "manifest_json": atlas.join("manifest.json"),
        "recommended_start": card,
        "cards": [{
            "id": "core", "title": TITLE, "path": "00-core-map.md", "lines": 1, "why": TITLE
        }],
        "message": TITLE
    });
    fs::write(atlas.join("manifest.json"), manifest.to_string()).expect("manifest");
    card
}

#[test]
fn context_atlas_does_not_list_cards_from_the_project_directory() {
    let (_dir, root, home) = project();
    add_project_atlas(&root);
    let answer = Server::start(&root, &home).call("loctree/contextAtlas", json!({}));
    assert!(answer.get("error").is_none(), "{answer}");
    assert!(!answer.to_string().contains(TITLE), "{answer}");
}

#[test]
fn context_atlas_lists_the_cards_in_its_own_cache() {
    let (_dir, root, home) = project();
    let mut server = Server::start(&root, &home);
    let pack = server.call("loctree/contextPack", json!({}));
    assert_eq!(pack["result"]["card"], "core", "the atlas exists: {pack}");
    let answer = server.call("loctree/contextAtlas", json!({}));
    assert_eq!(answer["result"]["status"], "ready", "{answer}");
}

#[test]
fn a_card_in_the_project_directory_is_not_opened() {
    let (_dir, root, home) = project();
    let card = add_project_atlas(&root);
    let answer = Server::start(&root, &home).call(
        "workspace/executeCommand",
        json!({"command": "loctree.openAtlasCard", "arguments": [{"card_path": card}]}),
    );
    assert_ne!(answer["result"]["ok"], true, "{answer}");
}

/// The directory of the only checkout in the cache of the server.
fn checkout(home: &Path) -> PathBuf {
    let mut found: Vec<PathBuf> = fs::read_dir(home.join("cache/checkouts"))
        .expect("checkouts")
        .map(|entry| entry.expect("checkout").path())
        .filter(|path| path.join(loctree::snapshot_db::SNAPSHOT_DB_FILE).is_file())
        .collect();
    assert_eq!(found.len(), 1, "{found:?}");
    found.remove(0)
}

#[test]
fn editors_open_only_the_report_from_the_workspace_cache() {
    let (_dir, root, home) = project();
    let local_report = root.join(".loctree/report.html");
    fs::create_dir_all(local_report.parent().unwrap()).expect("legacy project directory");
    fs::write(&local_report, "<h1>Project file</h1>").expect("legacy report");
    let mut server = Server::start(&root, &home);
    let command = json!({"command": "loctree.openReport"});

    let missing = server.call("workspace/executeCommand", command.clone());
    assert_eq!(missing["result"]["ok"], false, "{missing}");
    assert_eq!(missing["result"]["reason"], "missing", "{missing}");

    let report = home
        .join("cache/projects")
        .join(checkout(&home).file_name().expect("checkout ID"))
        .join("report.html");
    fs::create_dir_all(report.parent().unwrap()).expect("report cache directory");
    fs::write(&report, "<!DOCTYPE html>\n<h1>Older cached report</h1>").expect("old cached report");
    let stale = server.call("workspace/executeCommand", command.clone());
    assert_eq!(stale["result"]["ok"], false, "{stale}");
    assert_eq!(stale["result"]["reason"], "version_mismatch", "{stale}");

    let html = format!(
        "<!DOCTYPE html>\n<!-- loctree-report {} {} -->\n<h1>Cached report</h1>",
        loctree::snapshot::ANALYSIS_GENERATION,
        env!("CARGO_PKG_VERSION")
    );
    let old = html.replace(
        loctree::snapshot::ANALYSIS_GENERATION,
        "loctree-structural-v1",
    );
    fs::write(&report, old).expect("report with an older analysis generation");
    let stale = server.call("workspace/executeCommand", command.clone());
    assert_eq!(stale["result"]["ok"], false, "{stale}");
    assert_eq!(stale["result"]["reason"], "version_mismatch", "{stale}");

    fs::write(&report, &html).expect("cached report");
    let found = server.call("workspace/executeCommand", command.clone());
    assert_eq!(found["result"]["ok"], true, "{found}");
    assert_eq!(found["result"]["report_path"], json!(report), "{found}");

    #[cfg(unix)]
    {
        fs::write(&local_report, html).expect("project report with the current header");
        fs::remove_file(&report).expect("replace cached report");
        std::os::unix::fs::symlink(&local_report, &report).expect("symlink");
        let refused = server.call("workspace/executeCommand", command);
        assert_eq!(refused["result"]["ok"], false, "{refused}");
    }
}

/// Name an older analysis generation everywhere the store names its own.
fn make_older(store: &Path) {
    let db = rusqlite::Connection::open(store).expect("store");
    let current: String = db
        .query_row(
            "SELECT value FROM meta WHERE key = 'analysis_generation'",
            [],
            |row| row.get(0),
        )
        .expect("generation");
    let names = [current.as_str(), "loctree-structural-v1-older"];
    db.execute("UPDATE meta SET value = ?2 WHERE value = ?1", names)
        .expect("meta");
    let changed = db
        .execute(
            "UPDATE sections SET payload_json = replace(payload_json, ?1, ?2) \
             WHERE name = 'metadata' AND instr(payload_json, ?1) > 0",
            names,
        )
        .expect("metadata");
    assert_eq!(changed, 1, "the snapshot names its analysis generation");
}

#[test]
fn the_server_answers_when_the_index_is_from_an_older_version() {
    let (_dir, root, home) = project();
    drop(Server::start(&root, &home));
    make_older(&checkout(&home).join(loctree::snapshot_db::SNAPSHOT_DB_FILE));
    let found = Server::start(&root, &home).call("loctree/find", json!({"query": "deadOne"}));
    assert!(found.to_string().contains("src/a.ts"), "{found}");
}

/// Cards follow the rules of the version that wrote them. After an upgrade
/// they are made again before they are shown.
#[test]
fn cards_of_an_older_version_are_not_shown_after_an_upgrade() {
    let (_dir, root, home) = project();
    drop(Server::start(&root, &home));
    let atlas = checkout(&home).join("context-atlas");
    fs::create_dir_all(&atlas).expect("atlas");
    let card = atlas.join("03-intent-map.md");
    fs::write(&card, format!("# Intent Map\n\n{TITLE}\n")).expect("card");
    // The form of an older version. It names no analysis generation.
    let manifest = json!({
        "protocol": "loctree.context_atlas.v1",
        "status": "atlas_ready",
        "project": root,
        "snapshot": "main@1234567",
        "generated_at": "2026-01-01T00:00:00Z",
        "atlas_dir": atlas,
        "manifest": atlas.join("manifest.md"),
        "manifest_json": atlas.join("manifest.json"),
        "recommended_start": card,
        "identity": {"atlas_id": "project", "kind": "project"},
        "atlases": [],
        "domain_owners": {"intent": "03-intent-map"},
        "cards": [{
            "id": "intent", "title": "Intent Map", "path": "03-intent-map.md",
            "lines": 3, "bytes": 42, "why": "Decisions", "truncated": false
        }],
        "message": "This atlas contains the repo context."
    });
    fs::write(atlas.join("manifest.json"), manifest.to_string()).expect("manifest");

    let mut server = Server::start(&root, &home);
    let listed = server.call("loctree/contextAtlas", json!({}));
    if listed["result"]["status"] == "ready" {
        let start = listed["result"]["recommended_start"]
            .as_str()
            .expect("start");
        let shown = fs::read_to_string(start).expect("card");
        assert!(!shown.contains(TITLE), "an older card is ready: {listed}");
    }
    let opened = server.call(
        "workspace/executeCommand",
        json!({"command": "loctree.openAtlasCard", "arguments": [{"card_path": card}]}),
    );
    if opened["result"]["ok"] == true {
        let shown = fs::read_to_string(&card).expect("card");
        assert!(!shown.contains(TITLE), "an older card is opened: {opened}");
    }
}

/// Wait until the server finds a name in the current source.
fn wait_for(server: &mut Server, name: &str) {
    let started = Instant::now();
    loop {
        let found = server.call("loctree/find", json!({"query": name}));
        if found.to_string().contains("src/a.ts") {
            return;
        }
        assert!(started.elapsed() < DEADLINE, "{name} is missing: {found}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// A new index counts its changes from the beginning. An open editor has to
/// accept it, although it has seen a higher number before.
#[test]
fn an_open_editor_follows_changes_after_the_cache_was_cleaned() {
    let (_dir, root, home) = project();
    let mut server = Server::start_with(&root, &home, true);
    let write = |name: &str| {
        let source = format!(
            "export function deadOne() {{ return 2; }}\nexport function {name}() {{ return 3; }}\n"
        );
        fs::write(root.join("src/a.ts"), source).expect("source");
    };
    for name in ["firstEdit", "secondEdit", "thirdEdit", "fourthEdit"] {
        write(name);
        wait_for(&mut server, name);
    }
    for name in ["checkouts", "projects", "blobs"] {
        let path = home.join("cache").join(name);
        if path.exists() {
            fs::remove_dir_all(path).expect("clean the cache");
        }
    }
    write("afterCleaning");
    wait_for(&mut server, "afterCleaning");
    let old = server.call("loctree/find", json!({"query": "fourthEdit"}));
    assert!(!old.to_string().contains("src/a.ts"), "{old}");
}

/// The answer for a directory outside the workspace is an error, not the
/// content of the open project.
#[test]
fn a_question_about_an_unknown_project_is_not_answered_from_the_open_one() {
    let (_dir, root, home) = project();
    let other = root.with_file_name("other");
    fs::create_dir_all(other.join("src")).expect("other project");
    fs::write(other.join("src/b.ts"), "export function onlyThere() {}\n").expect("source");
    let mut server = Server::start(&root, &home);
    let known = server.call("loctree/find", json!({"query": "deadOne", "project": root}));
    assert!(known.to_string().contains("src/a.ts"), "{known}");
    for unknown in [other, root.with_file_name("missing")] {
        let params = json!({"query": "deadOne", "project": unknown});
        let answer = server.call("loctree/find", params);
        assert!(!answer.to_string().contains("src/a.ts"), "{answer}");
        assert!(answer.get("error").is_some(), "{answer}");
        let text = answer["error"]["message"].to_string();
        let name = unknown.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            text.contains(&name),
            "the message names the project: {answer}"
        );
    }
}
