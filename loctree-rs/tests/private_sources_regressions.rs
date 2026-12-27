//! Private file content must not reach the caller through error messages,
//! malformed files or links that leave the checkout.

use std::fs;
use std::process::Command;
use std::time::Duration;

use assert_cmd::cargo::cargo_bin_cmd;
use tempfile::TempDir;

const SECRET: &str = "Zq7PrivateValue";

fn checkout(files: &[(&str, &str)]) -> TempDir {
    let dir = TempDir::new().expect("project");
    for (path, body) in files {
        let full = dir.path().join(path);
        fs::create_dir_all(full.parent().expect("parent")).expect("fixture dir");
        fs::write(full, body).expect("fixture");
    }
    for args in [&["init", "-q"][..], &["add", "-Af", "."]] {
        let status = Command::new("git")
            .args(args)
            .current_dir(dir.path())
            .status()
            .expect("run git");
        assert!(status.success(), "git {args:?}");
    }
    dir
}

/// Both streams, or `None` when the command had to be stopped.
fn run(dir: &TempDir, args: &[&str]) -> Option<String> {
    let cache = TempDir::new().expect("cache");
    let output = cargo_bin_cmd!("loct")
        .current_dir(dir.path())
        .env("LOCT_CACHE_DIR", cache.path())
        .args(args)
        .timeout(Duration::from_secs(20))
        .output()
        .expect("run loct");
    output.status.code().map(|_| {
        format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

/// A TOML error quotes the line it could not read.
#[test]
fn a_policy_error_does_not_quote_a_private_file() {
    let dir = checkout(&[
        ("src/lib.rs", "pub fn plain() {}\n"),
        (".env", &format!("DB_PASS={SECRET}\n")),
    ]);
    let answer = run(&dir, &["lint", "--policy", ".env"]).expect("finished");
    assert!(!answer.contains(SECRET), "{answer}");
}

#[cfg(unix)]
#[test]
fn a_config_error_does_not_quote_a_private_file() {
    let dir = checkout(&[
        ("src/lib.rs", "pub fn plain() {}\n"),
        (".env", &format!("DB_PASS={SECRET}\n")),
        (".loctree/keep", ""),
    ]);
    std::os::unix::fs::symlink("../.env", dir.path().join(".loctree/config.toml")).expect("link");
    let answer = run(&dir, &["find", "plain"]).expect("finished");
    assert!(!answer.contains(SECRET), "{answer}");
}

/// The last line of a quoted key ends in `==`, which reads as `NAME=`.
#[test]
fn env_truth_does_not_take_a_key_line_for_a_name() {
    let dir = checkout(&[
        ("src/lib.rs", "pub fn plain() {}\n"),
        (
            ".env",
            &format!(
                "SIGNING_KEY=\"-----BEGIN PRIVATE KEY-----\nMIIabc+def/ghi\n{SECRET}==\n\
                 -----END PRIVATE KEY-----\"\nPORT=1\n"
            ),
        ),
    ]);
    let answer = run(&dir, &["env-truth", "--all"]).expect("finished");
    assert!(
        answer.contains("SIGNING_KEY") && answer.contains("PORT"),
        "{answer}"
    );
    assert!(!answer.contains(SECRET), "{answer}");
}

#[test]
fn env_truth_finishes_on_a_malformed_yaml_file() {
    let dir = checkout(&[
        ("src/lib.rs", "pub fn plain() {}\n"),
        (".env", "PORT=1\n"),
        ("secrets.yaml", "kind: Secret\n  bad: [unclosed\n key: x\n"),
    ]);
    let answer = run(&dir, &["env-truth", "--all"]);
    assert!(
        answer.is_some_and(|text| text.contains("PORT")),
        "it never ended"
    );
}

/// Every other command stops at the edge of the checkout.
#[cfg(unix)]
#[test]
fn suppressions_do_not_follow_a_link_out_of_the_checkout() {
    let outside = TempDir::new().expect("outside");
    let target = outside.path().join("near.rs");
    fs::write(
        &target,
        format!("#[allow(dead_code)] // nosemgrep {SECRET}\nfn near() {{}}\n"),
    )
    .expect("fixture");
    let dir = checkout(&[("src/lib.rs", "pub fn plain() {}\n")]);
    std::os::unix::fs::symlink(&target, dir.path().join("src/link.rs")).expect("link");
    let answer = run(&dir, &["suppressions", "--json"]).expect("finished");
    assert!(!answer.contains(SECRET), "{answer}");
}
