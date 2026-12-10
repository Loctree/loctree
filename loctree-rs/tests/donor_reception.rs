//! Public contracts for the four div0 donor changes, exercised through the CLI.
use assert_cmd::cargo::cargo_bin_cmd;
use git2::{Repository, Signature};
use serde_json::Value;
use std::path::Path;
use tempfile::TempDir;

struct Project {
    root: TempDir,
    cache: TempDir,
}
impl Project {
    fn new(files: &[(&str, &str)]) -> Self {
        let project = Self {
            root: TempDir::new().expect("source"),
            cache: TempDir::new().expect("cache"),
        };
        Repository::init(project.root.path()).expect("repository");
        for (path, source) in files {
            project.write(path, source);
        }
        project.commit(files.iter().map(|(path, _)| *path));
        project
    }
    fn write(&self, path: &str, source: &str) {
        let path = self.root.path().join(path);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("directories");
        std::fs::write(path, source).expect("source");
    }
    fn commit<'a>(&self, paths: impl IntoIterator<Item = &'a str>) {
        let repo = Repository::open(self.root.path()).expect("repo");
        let mut index = repo.index().expect("index");
        for path in paths {
            index.add_path(Path::new(path)).expect("force add fixture");
        }
        index.write().expect("index write");
        let tree = repo
            .find_tree(index.write_tree().expect("tree id"))
            .expect("tree");
        let parent = repo.head().ok().and_then(|h| h.peel_to_commit().ok());
        let sig = Signature::now("Fixture", "fixture@example.invalid").expect("signature");
        repo.commit(
            Some("HEAD"),
            &sig,
            &sig,
            "fixture",
            &tree,
            &parent.iter().collect::<Vec<_>>(),
        )
        .expect("commit");
    }
    fn run(&self, args: &[&str]) -> Value {
        let out = cargo_bin_cmd!("loct")
            .current_dir(self.root.path())
            .env("LOCT_CACHE_DIR", self.cache.path())
            .env("LOCT_NO_GITIGNORE", "1")
            .args(args)
            .output()
            .expect("CLI");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).expect("JSON")
    }
}

#[test]
fn rust_channels_preserve_default_array_and_object_counts() {
    let p = Project::new(&[(
        "lib.rs",
        "fn a() { let (take_tx, mut take_rx) = tokio::sync::mpsc::channel::<Take>(1); take_tx.send(take); take_rx.recv(); }\nfn b() { let (take_tx, take_rx) = tokio::sync::mpsc::channel::<Take>(1); take_tx.send(take); }\nfn typed(take_rx: tokio::sync::mpsc::Receiver<Take>) { take_rx.recv(); }\n",
    )]);
    assert!(p.run(&["events", "--json"]).is_array());
    let pipeline = p.run(&["pipelines", "--json"]);
    let channels = &pipeline["channels"];
    assert_eq!(channels["stats"]["channels"], 2);
    assert_eq!(channels["stats"]["observedBoth"], 1);
    assert_eq!(channels["stats"]["sendOnly"], 1);
    assert_eq!(channels["stats"]["unresolved"], 1);
    assert!(
        channels["items"]
            .as_array()
            .expect("items")
            .iter()
            .all(|i| i["runtime_proven"] == false)
    );
    let events = p.run(&["events", "--limit", "5", "--json"]);
    assert_eq!(
        events["channels"]["channels"],
        channels["stats"]["channels"]
    );
    assert_eq!(
        events["channels"]["observed_both"],
        channels["stats"]["observedBoth"]
    );
}

#[test]
fn identical_payloads_and_names_across_files_never_pair() {
    let p = Project::new(&[
        (
            "a.rs",
            "fn a(tx: tokio::sync::mpsc::Sender<Take>) { tx.send(take); }",
        ),
        (
            "b.rs",
            "fn b(rx: tokio::sync::mpsc::Receiver<Take>) { rx.recv(); }",
        ),
        (
            "c.rs",
            "fn c() { let (tx, rx) = tokio::sync::mpsc::channel::<Take>(1); tx.send(take); }",
        ),
        (
            "d.rs",
            "fn d() { let (tx, rx) = tokio::sync::mpsc::channel::<Take>(1); rx.recv(); }",
        ),
    ]);
    let pipeline = p.run(&["pipelines", "--json"]);
    let stats = &pipeline["channels"]["stats"];
    assert_eq!(stats["observedBoth"], 0);
    assert_eq!(stats["sendOnly"], 1);
    assert_eq!(stats["recvOnly"], 1);
    assert_eq!(stats["unresolved"], 2);
}

#[test]
fn ignored_tracked_directory_matches_historical_same_commit() {
    let p = Project::new(&[
        (".gitignore", "Bridge/\n"),
        ("Bridge/keep.swift", "public func authored_bridge() {}\n"),
    ]);
    p.write("Bridge/scratch.swift", "public func scratch() {}\n");
    let paths = p.run(&["[.files[].path]"]);
    assert!(
        paths
            .as_array()
            .expect("paths")
            .contains(&Value::from("Bridge/keep.swift"))
    );
    assert!(
        !paths
            .as_array()
            .expect("paths")
            .contains(&Value::from("Bridge/scratch.swift"))
    );
    let diff = p.run(&["diff", "--since", "HEAD", "--json"]);
    assert_eq!(diff["exports"]["added"], serde_json::json!([]));
    assert_eq!(diff["exports"]["removed"], serde_json::json!([]));
}

#[test]
fn generated_content_fence_keeps_authored_api_at_reused_path() {
    let generated = "// This file was autogenerated by some hand-written code.\n// Trust me, you don't want to mess with it!\nimport Foundation\npublic func generated_api() {}\n";
    let p = Project::new(&[("bridge.swift", generated)]);
    p.write("bridge.swift", "public func authored_api() {}\n");
    p.commit(["bridge.swift"]);
    let forward = p.run(&["diff", "--since", "HEAD~1", "--to", "HEAD", "--json"]);
    let backward = p.run(&["diff", "--since", "HEAD", "--to", "HEAD~1", "--json"]);
    assert_eq!(forward["exports"]["added"][0]["name"], "authored_api");
    assert_eq!(backward["exports"]["removed"][0]["name"], "authored_api");
    assert_eq!(forward["exports"]["removed"], serde_json::json!([]));
    assert_eq!(backward["exports"]["added"], serde_json::json!([]));
    assert_eq!(forward["exports"]["artifact_excluded"]["generated"], 1);
}

#[test]
fn python_and_typescript_keep_events_without_rust_channel_claims() {
    for (path, source) in [
        ("main.py", "def send():\n    return 'take_rx.recv()'\n"),
        ("main.ts", "export const send = () => 'take_rx.recv()';\n"),
    ] {
        let p = Project::new(&[(path, source)]);
        assert!(p.run(&["events", "--json"]).is_array());
        let result = p.run(&["pipelines", "--json"]);
        assert_eq!(result["channels"]["stats"]["channels"], 0);
        assert_eq!(result["channels"]["stats"]["unresolved"], 0);
    }
}
