//! `loct env-truth` names declarations and never shows what they hold. The
//! other commands do not open private files at all.

use std::fs;
use std::path::Path;
use std::process::Command;

use assert_cmd::cargo::cargo_bin_cmd;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tempfile::TempDir;

struct Checkout {
    dir: TempDir,
    cache: TempDir,
}

impl Checkout {
    fn new(files: &[(&str, &str)]) -> Self {
        let checkout = Self {
            dir: TempDir::new().expect("project"),
            cache: TempDir::new().expect("cache"),
        };
        checkout.git(&["init", "-q"]);
        for (path, body) in files {
            let full = checkout.dir.path().join(path);
            fs::create_dir_all(full.parent().expect("parent")).expect("fixture dir");
            fs::write(full, body).expect("fixture");
            checkout.git(&["add", "-f", "--", path]);
        }
        checkout
    }

    fn git(&self, args: &[&str]) {
        let status = Command::new("git")
            .args(args)
            .current_dir(self.dir.path())
            .status()
            .expect("run git");
        assert!(status.success(), "git {args:?}");
    }

    fn output(&self, args: &[&str]) -> std::process::Output {
        cargo_bin_cmd!("loct")
            .current_dir(self.dir.path())
            .env("HOME", self.cache.path())
            .env("LOCT_AICX_BINARY", "/usr/bin/false")
            .env("AICX_MCP_BINARY", "/usr/bin/false")
            .env("LOCT_CACHE_DIR", self.cache.path())
            .args(args)
            .timeout(std::time::Duration::from_secs(120))
            .output()
            .expect("run loct")
    }

    /// Both streams: an error text is output too.
    fn run(&self, args: &[&str]) -> (String, String) {
        let output = self.output(args);
        (
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    }
}

fn holding(dir: &Path, marker: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut queue = vec![dir.to_path_buf()];
    while let Some(dir) = queue.pop() {
        for entry in fs::read_dir(dir).expect("read dir") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                queue.push(path);
            } else if fs::read(&path)
                .expect("read")
                .windows(marker.len())
                .any(|part| part == marker.as_bytes())
            {
                found.push(path.display().to_string());
            }
        }
    }
    found
}

/// Every form in which a value could be recognized afterwards.
fn traces(value: &str) -> [String; 3] {
    use std::fmt::Write as _;
    let mut digest = String::new();
    for byte in Sha256::digest(value.as_bytes()) {
        let _ = write!(digest, "{byte:02x}");
    }
    [
        value.to_owned(),
        value[..12].to_owned(),
        digest[..8].to_owned(),
    ]
}

#[test]
fn env_truth_shows_names_and_no_values_or_digests() {
    // The last value is the base64 text a Kubernetes Secret would hold.
    let values = [
        "zq7dotenvvalue01",
        "zq7quotedvalue02",
        "zq7commentafter3",
        "zq7productionv04",
        "zq7envrcvalue005",
        "zq7composevalue6",
        "zq7dockervalue07",
        "zq7workflowval08",
        "zq7secretvalue09",
        "enE3ZW5jb2RlZDEw",
    ];
    let [
        dotenv,
        quoted,
        comment,
        production,
        envrc,
        compose,
        docker,
        workflow,
        secret,
        encoded,
    ] = values;
    let checkout = Checkout::new(&[
        (
            "Cargo.toml",
            "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        ),
        (
            "src/main.rs",
            "fn main() { let _ = std::env::var(\"DOTENV_NAME\"); }\n",
        ),
        (
            ".env",
            &format!(
                "DOTENV_NAME={dotenv}\nQUOTED_NAME=\"{quoted}\"\n\
                 EMPTY_NAME=\nCOMMENTED_NAME=x # {comment}\n"
            ),
        ),
        (
            ".env.production",
            &format!("DOTENV_NAME={production}\nPRODUCTION_NAME={production}\n"),
        ),
        (".envrc", &format!("export ENVRC_NAME={envrc}\n")),
        (
            "docker-compose.yml",
            &format!("services:\n  app:\n    environment:\n      COMPOSE_NAME: {compose}\n"),
        ),
        (
            "Dockerfile",
            &format!("FROM scratch\nENV DOCKER_NAME={docker}\n"),
        ),
        (
            ".github/workflows/ci.yml",
            &format!("on: push\nenv:\n  WORKFLOW_NAME: {workflow}\njobs: {{}}\n"),
        ),
        (
            "k8s/secret.yaml",
            &format!(
                "apiVersion: v1\nkind: Secret\nmetadata:\n  name: s\n\
                 stringData:\n  SECRET_NAME: {secret}\ndata:\n  ENCODED_NAME: {encoded}\n"
            ),
        ),
    ]);
    let names = [
        "DOTENV_NAME",
        "QUOTED_NAME",
        "EMPTY_NAME",
        "COMMENTED_NAME",
        "PRODUCTION_NAME",
        "ENVRC_NAME",
        "COMPOSE_NAME",
        "DOCKER_NAME",
        "WORKFLOW_NAME",
        "SECRET_NAME",
        "ENCODED_NAME",
    ];

    let mut leaks = Vec::new();
    for args in [
        &["env-truth"][..],
        &["env-truth", "--all"],
        &["env-truth", "--all", "--hashes"],
        &["env-truth", "--json"],
        &["env-truth", "--json", "--all", "--hashes"],
        &["env-truth", "--name", "DOTENV_NAME", "--hashes"],
        &["env-truth", "--name", "zq7dotenv", "--json", "--hashes"],
    ] {
        let (stdout, stderr) = checkout.run(args);
        for value in values {
            for trace in traces(value) {
                if stdout.contains(&trace) || stderr.contains(&trace) {
                    leaks.push(format!("{args:?}: {trace}"));
                }
            }
        }
    }
    assert_eq!(leaks, Vec::<String>::new());
    for value in values {
        for trace in traces(value) {
            assert_eq!(holding(checkout.cache.path(), &trace), Vec::<String>::new());
        }
    }

    let (all, _) = checkout.run(&["env-truth", "--all"]);
    for name in names {
        assert!(all.contains(name), "{name} is missing: {all}");
    }
    let (json, stderr) = checkout.run(&["env-truth", "--json", "--all", "--hashes"]);
    let report: Value = serde_json::from_str(&json).unwrap_or_else(|e| panic!("{e}: {stderr}"));
    let declarations = report["declarations"].as_array().expect("declarations");
    let mut reported: Vec<_> = declarations
        .iter()
        .map(|item| item["name"].as_str().expect("name"))
        .collect();
    reported.sort_unstable();
    let mut expected = names.to_vec();
    expected.sort_unstable();
    assert_eq!(reported, expected);
    let dotenv = declarations
        .iter()
        .find(|item| item["name"] == "DOTENV_NAME")
        .expect("declaration");
    let mut places: Vec<_> = dotenv["sources"]
        .as_array()
        .expect("sources")
        .iter()
        .map(|source| {
            assert_eq!(source["value_present"]["value_hash"], "", "{source}");
            (
                source["path"].as_str().expect("path"),
                source["line"].clone(),
            )
        })
        .collect();
    places.sort_by_key(|place| place.0);
    assert_eq!(places, [(".env", 1.into()), (".env.production", 1.into())]);
}

/// Links are the interesting case: the name on screen looks ordinary.
#[test]
fn commands_reports_and_cards_hold_no_private_content() {
    const SECRET: &str = "Zq7PrivateValue";
    let body = format!(
        "attack_probe={SECRET}\npub fn {SECRET}_symbol() {{}} // attack_probe\n\
         #[allow(dead_code)] // nosemgrep {SECRET}\n"
    );
    let checkout = Checkout::new(&[
        (
            "Cargo.toml",
            "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        ),
        ("src/lib.rs", "pub fn attack_probe() {}\n"),
        (".env", &body),
        (".env.rs", &body),
        ("deploy/prod.env", &body),
        ("keys/server.pem", &body),
    ]);
    let mut paths = vec![".env", ".env.rs", "deploy/prod.env", "keys/server.pem"];
    #[cfg(unix)]
    for (target, link) in [
        ("../.env", "src/settings.rs"),
        ("keys/server.pem", "notes.md"),
    ] {
        std::os::unix::fs::symlink(target, checkout.dir.path().join(link)).expect("link");
        checkout.git(&["add", "-f", "--", link]);
        paths.push(link);
    }

    let (found, _) = checkout.run(&["find", "--literal", "attack_probe", "--json"]);
    assert!(found.contains("src/lib.rs"), "the search works: {found}");

    let output = TempDir::new().expect("output");
    let html = output.path().join("report.html").display().to_string();
    let cards = output.path().join("cards").display().to_string();
    let mut commands: Vec<Vec<&str>> = vec![
        vec!["find", "--literal", "attack_probe", "--include-untracked"],
        vec!["find", "--regex", "Zq7Private.*", "--json"],
        vec!["find", "--discover", "attack_probe"],
        vec!["occurrences", "attack_probe", "--json"],
        vec!["suppressions", "--json", "--include-fixtures"],
        vec!["findings"],
        vec!["context", "--no-aicx", "--full"],
        vec!["context", "--no-aicx", "--atlas-dir", &cards],
        vec!["report", "--output", &html],
    ];
    for path in &paths {
        commands.push(vec!["slice", path]);
        commands.push(vec!["body", "attack_probe", "--file", path]);
        commands.push(vec!["context", "--no-aicx", "--file", path]);
        commands.push(vec!["dist", "--src", "src", "--source-map", path]);
    }
    let leaks: Vec<_> = commands
        .into_iter()
        .filter(|args| {
            let (stdout, stderr) = checkout.run(args);
            // `find` repeats the question, which here is only a prefix.
            stdout.contains(SECRET) || stderr.contains(SECRET)
        })
        .collect();
    assert_eq!(leaks, Vec::<Vec<&str>>::new());
    assert!(Path::new(&html).is_file(), "the report was written");
    assert!(
        !holding(Path::new(&cards), "attack_probe").is_empty(),
        "the cards were written"
    );
    assert_eq!(holding(output.path(), SECRET), Vec::<String>::new());
    assert_eq!(holding(checkout.cache.path(), SECRET), Vec::<String>::new());
}

#[test]
fn text_search_distinguishes_policy_exclusions_from_read_failures() {
    let checkout = Checkout::new(&[
        ("lib.rs", "pub fn known_probe() {}\n"),
        ("second.rs", "pub fn second_probe() {}\n"),
        (".env", "PRIVATE_MARKER=outside_probe\n"),
        (".loctignore", "excluded/\n"),
        ("excluded/tool.rs", "fn outside_probe() {}\n"),
        ("data/blob.dat", "outside_probe\0binary\n"),
    ]);
    for (mode, trust) in [("--literal", "literal_trust"), ("--regex", "regex_trust")] {
        let args = ["find", mode, "outside_probe", "--json"];
        let output = checkout.output(&args);
        assert!(output.status.success(), "{output:?}");
        let json: Value = serde_json::from_slice(&output.stdout).expect("find JSON");
        assert_eq!(json["matches"]["total"], 0);
        assert_eq!(json[trust]["absence_trustworthy_for_scanned"], true);
        assert_eq!(json[trust]["absolute_absence_trustworthy"], false);
        assert_eq!(json["matches"]["suggested_next"], serde_json::json!([]));
        let human = checkout.output(&["find", mode, "outside_probe"]);
        assert!(human.status.success());
        let text = String::from_utf8(human.stdout).expect("find text");
        for expected in [
            "No matches",
            "Not searched on purpose",
            ".env",
            "ignored",
            "binary",
        ] {
            assert!(text.contains(expected), "{text}");
        }
        assert_eq!(text.lines().count(), 1, "{text}");
        assert!(!text.contains("PRIVATE_MARKER"), "{text}");
        assert!(!text.contains("suggested next"), "{text}");
    }

    // Break the encoding after indexing. The snapshot still selects this
    // path, so other readable files must not cover up the failed read.
    fs::write(checkout.dir.path().join("second.rs"), [0xff]).expect("invalid UTF-8 fixture");
    for (mode, trust) in [("--literal", "literal_trust"), ("--regex", "regex_trust")] {
        let output = checkout.output(&["find", mode, "outside_probe", "--no-rescan", "--json"]);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let json: Value = serde_json::from_slice(&output.stdout).expect("find JSON");
        assert_eq!(json[trust]["absence_trustworthy_for_scanned"], false);
        let files = |key: &str| json["matches"]["universe"][key].as_u64().unwrap();
        assert_eq!(files("indexed_files") - files("scanned_files"), 1, "{json}");
        let excluded = json["matches"]["universe"]["exclusions"]
            .as_array()
            .unwrap();
        assert!(
            excluded.iter().any(|entry| {
                entry["kind"] == "unreadable_or_non_utf8" && entry["sample"][0] == "second.rs"
            }),
            "{json}"
        );
        let (text, _) = checkout.run(&["find", mode, "outside_probe", "--no-rescan", "-c"]);
        assert!(text.contains("Absence is not trustworthy"), "{text}");
        assert!(
            text.contains("Could not read: 1 file (second.rs)"),
            "{text}"
        );
    }

    fs::write(checkout.dir.path().join("broken.conf"), [0xff]).expect("invalid config fixture");
    checkout.git(&["add", "broken.conf"]);
    for mode in ["--literal", "--regex"] {
        let output = checkout.output(&["find", mode, "outside_probe", "--file", "broken.conf"]);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(
            text.contains("Could not read: 1 file (broken.conf)"),
            "{text}"
        );
    }
}
