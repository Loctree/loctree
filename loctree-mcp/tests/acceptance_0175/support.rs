//! Real stdio clients and Git fixtures shared by the acceptance groups.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;

/// Generous for a debug build on a busy machine, finite so a hang fails.
pub const ANSWER_DEADLINE: Duration = Duration::from_secs(180);
pub const SCAN_NOTICE: &str = "running initial scan";

pub struct Client {
    child: Child,
    stdin: ChildStdin,
    answers: mpsc::Receiver<Value>,
    stderr: Arc<Mutex<String>>,
    next_id: u64,
    project: PathBuf,
}

/// The binary under test. `LOCTREE_MCP_ACCEPTANCE_BIN` points the same
/// contract at another build, for example an already released one.
fn binary() -> PathBuf {
    std::env::var_os("LOCTREE_MCP_ACCEPTANCE_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_loctree-mcp")))
}

impl Client {
    pub fn start(project: &Path, cache: &Path) -> Self {
        Self::start_with(project, cache, &[])
    }

    pub fn start_with(project: &Path, cache: &Path, env: &[(&str, &str)]) -> Self {
        Self::start_with_args(project, cache, env, &[])
    }

    /// A variable with an empty value is removed, so that its default applies.
    pub fn start_with_args(
        project: &Path,
        cache: &Path,
        env: &[(&str, &str)],
        args: &[&str],
    ) -> Self {
        let mut command = Command::new(binary());
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("LOCT_") {
                command.env_remove(key);
            }
        }
        command
            .args(args)
            .current_dir(project)
            .env("HOME", cache)
            .env("LOCT_AICX_BINARY", "/usr/bin/false")
            .env("AICX_MCP_BINARY", "/usr/bin/false")
            .env("LOCT_CACHE_DIR", cache)
            .envs(env.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (key, _) in env.iter().filter(|(_, value)| value.is_empty()) {
            command.env_remove(key);
        }
        let mut child = command.spawn().expect("spawn loctree-mcp");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = BufReader::new(child.stdout.take().expect("stdout"));
        let (sender, answers) = mpsc::channel();
        thread::spawn(move || {
            for line in stdout.lines().map_while(Result::ok) {
                let Ok(message) = serde_json::from_str(&line) else {
                    return;
                };
                if sender.send(message).is_err() {
                    return;
                }
            }
        });
        let stderr = Arc::new(Mutex::new(String::new()));
        let sink = Arc::clone(&stderr);
        let pipe = BufReader::new(child.stderr.take().expect("stderr"));
        thread::spawn(move || {
            for line in pipe.lines().map_while(Result::ok) {
                let mut text = sink.lock().expect("stderr sink");
                text.push_str(&line);
                text.push('\n');
            }
        });
        let mut client = Self {
            child,
            stdin,
            answers,
            stderr,
            next_id: 1,
            project: project.to_path_buf(),
        };
        client.send(
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "acceptance-0175", "version": "0.0.1"}
            }),
        );
        client.write(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        client
    }

    // A refused server closes its pipe. The missing answer reports that.
    fn write(&mut self, message: Value) {
        let _ = writeln!(self.stdin, "{message}");
        let _ = self.stdin.flush();
    }

    pub fn send(&mut self, method: &str, params: Value) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.write(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        id
    }

    /// Queue a tool call without waiting for its answer.
    pub fn post(&mut self, tool: &str, mut arguments: Value) -> u64 {
        arguments["project"] = json!(self.project);
        self.send("tools/call", json!({"name": tool, "arguments": arguments}))
    }

    pub fn try_answer(&self, id: u64, limit: Duration) -> Option<Value> {
        let deadline = Instant::now() + limit;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let message = self.answers.recv_timeout(left).ok()?;
            if message.get("id").and_then(Value::as_u64) == Some(id) {
                return Some(message);
            }
        }
    }

    pub fn answer(&self, id: u64) -> Value {
        self.try_answer(id, ANSWER_DEADLINE)
            .unwrap_or_else(|| panic!("no answer {id}; server log:\n{}", self.log()))
    }

    pub fn text(&self, id: u64) -> String {
        let answer = self.answer(id);
        answer["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("no text in {answer}"))
            .to_owned()
    }

    pub fn call(&mut self, tool: &str, arguments: Value) -> String {
        let id = self.post(tool, arguments);
        self.text(id)
    }

    pub fn call_json(&mut self, tool: &str, arguments: Value) -> Value {
        let raw = self.call(tool, arguments);
        serde_json::from_str(&raw).unwrap_or_else(|error| panic!("{tool}: {error}: {raw}"))
    }

    pub fn log(&self) -> String {
        self.stderr.lock().expect("stderr sink").clone()
    }

    pub fn scans(&self) -> usize {
        self.log().matches(SCAN_NOTICE).count()
    }

    pub fn wait_for_scan(&self) {
        let deadline = Instant::now() + ANSWER_DEADLINE;
        while self.scans() == 0 {
            assert!(
                Instant::now() < deadline,
                "scan never started: {}",
                self.log()
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    pub fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.kill();
    }
}

/// A Git checkout with its own cache. Nothing outside both is touched.
pub struct Repo {
    dir: TempDir,
    pub cache: TempDir,
}

impl Repo {
    /// Every listed file is tracked, even one an ignore rule would hide.
    pub fn tracked(files: &[(&str, &str)]) -> Self {
        let repo = Self {
            dir: TempDir::new().expect("project dir"),
            cache: TempDir::new().expect("cache dir"),
        };
        repo.git(&["init", "-q"]);
        for (path, body) in files {
            repo.write(path, body);
            repo.git(&["add", "-f", "--", path]);
        }
        repo
    }

    pub fn path(&self) -> PathBuf {
        self.dir.path().canonicalize().expect("canonical project")
    }

    pub fn write(&self, path: &str, body: &str) {
        let full = self.dir.path().join(path);
        fs::create_dir_all(full.parent().expect("parent")).expect("fixture dir");
        fs::write(full, body).expect("fixture file");
    }

    pub fn git(&self, args: &[&str]) {
        let status = Command::new("git")
            .args([
                "-c",
                "user.name=fixture",
                "-c",
                "user.email=fixture@example.invalid",
            ])
            .args(["-c", "commit.gpgsign=false", "-c", "core.hooksPath="])
            .args(args)
            .current_dir(self.dir.path())
            .status()
            .expect("run git");
        assert!(status.success(), "git {args:?}");
    }

    pub fn client(&self) -> Client {
        Client::start(&self.path(), self.cache.path())
    }

    /// Bytes and modification time of every file outside `.git`.
    pub fn state(&self) -> BTreeMap<PathBuf, (Vec<u8>, std::time::SystemTime)> {
        let mut state = BTreeMap::new();
        let mut queue = vec![self.path()];
        while let Some(dir) = queue.pop() {
            for entry in fs::read_dir(dir).expect("read dir") {
                let entry = entry.expect("dir entry");
                let path = entry.path();
                let kind = entry.file_type().expect("file type");
                if kind.is_dir() {
                    if entry.file_name() != ".git" {
                        queue.push(path);
                    }
                } else if kind.is_file() {
                    let modified = entry.metadata().and_then(|m| m.modified()).expect("mtime");
                    state.insert(path.clone(), (fs::read(&path).expect("read"), modified));
                }
            }
        }
        state
    }
}

pub const MANIFEST: (&str, &str) = (
    "Cargo.toml",
    "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
);

pub fn lines(preview: &Value) -> Vec<String> {
    preview["lines"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|line| line.as_str().expect("line").to_owned())
        .collect()
}
