//! Ways around the private-file rule: links, renames, history, direct paths,
//! error texts, saved answers, submodules and parent directories.

use std::fs;
use std::path::Path;

use serde_json::{Value, json};
use tempfile::TempDir;

use crate::support::{Client, MANIFEST, Repo};

const TOKEN: &str = "attack_probe";
/// Part of every private value and of nothing else.
const SECRET: &str = "Zq7PrivateValue";
const PUBLIC: (&str, &str) = ("src/lib.rs", "pub fn attack_probe() {} // Zq7PublicValue\n");

/// Looks like a setting, a symbol and a silencer, so every reader has
/// something to report.
fn private_body(tag: &str) -> String {
    format!(
        "attack_probe={SECRET}_{tag}\npub fn {SECRET}_{tag}_symbol() {{}} // attack_probe\n\
         #[allow(dead_code)] // nosemgrep {SECRET}_{tag}\nCOPY {SECRET}_{tag}\n"
    )
}

/// The raw reply, so an error text counts as an answer too.
fn raw(client: &mut Client, tool: &str, arguments: Value) -> (String, String) {
    let label = format!("{tool} {arguments}");
    let id = client.post(tool, arguments);
    (label, client.answer(id).to_string())
}

fn ask_about_paths(client: &mut Client, paths: &[String]) -> Vec<(String, String)> {
    let mut answers = Vec::new();
    for path in paths {
        for (tool, arguments) in [
            ("slice", json!({"file": path})),
            ("slice", json!({"file": path, "rescan": true})),
            ("slice", json!({"files": ["src/lib.rs", path]})),
            ("impact", json!({"file": path})),
            ("context", json!({"file": path, "no_aicx": true})),
            ("focus", json!({"directory": path})),
            ("body", json!({"symbol": format!("{path}:1-4")})),
            ("body", json!({"symbol": TOKEN, "file": path})),
            (
                "find",
                json!({"name": TOKEN, "mode": "literal", "file": path, "full": true}),
            ),
            (
                "find",
                json!({"mode": "ast", "query": "(function_item) @f", "files": [path]}),
            ),
        ] {
            answers.push(raw(client, tool, arguments));
        }
    }
    answers
}

fn ask_about_everything(client: &mut Client) -> Vec<(String, String)> {
    let mut answers = Vec::new();
    for name in [TOKEN, SECRET, "COPY"] {
        for mode in ["symbols", "literal", "regex", "tagmap"] {
            for extra in ["", "full", "locations_only", "group_by_file"] {
                let mut arguments = json!({"name": name, "mode": mode});
                if !extra.is_empty() {
                    arguments[extra] = json!(true);
                }
                answers.push(raw(client, "find", arguments));
            }
        }
    }
    for (tool, arguments) in [
        ("context", json!({"no_aicx": true})),
        ("context", json!({"no_aicx": true, "format": "markdown"})),
        ("repo-view", json!({})),
        ("tree", json!({"show_hidden": true})),
        ("suppressions", json!({"include_fixtures": true})),
        ("follow", json!({"scope": "all"})),
    ] {
        answers.push(raw(client, tool, arguments));
    }
    answers
}

/// No answer holds a private value. `find` echoes the question, so the bare
/// marker is allowed there and any longer piece of a value is not.
fn assert_silent(answers: &[(String, String)]) {
    let leaks: Vec<_> = answers
        .iter()
        .filter(|(_, answer)| answer.contains(&format!("{SECRET}_")))
        .map(|(label, _)| label.as_str())
        .collect();
    assert!(
        leaks.is_empty(),
        "private content came back from {leaks:#?}"
    );
}

/// The same questions do find ordinary text, so silence means something.
fn assert_search_works(client: &mut Client) {
    let (_, answer) = raw(client, "find", json!({"name": TOKEN, "mode": "literal"}));
    assert!(answer.contains("Zq7PublicValue"), "{answer}");
}

fn owned(paths: &[&str]) -> Vec<String> {
    paths.iter().map(|path| (*path).to_owned()).collect()
}

fn files_under(dir: &Path) -> Vec<std::path::PathBuf> {
    let mut files = Vec::new();
    let mut queue = vec![dir.to_path_buf()];
    while let Some(dir) = queue.pop() {
        for entry in fs::read_dir(dir).expect("read dir") {
            let entry = entry.expect("dir entry");
            if entry.file_type().expect("file type").is_dir() {
                queue.push(entry.path());
            } else {
                files.push(entry.path());
            }
        }
    }
    files
}

#[test]
fn a_direct_path_does_not_open_a_private_file() {
    let paths = [
        ".env",
        "app/prod.env",
        ".Env.rs",
        ".netrc",
        ".aws/credentials",
        "keys/id_ed25519",
        "src/id_rsa.rs",
        "docs/prod.env.md",
        "keys/server.PEM",
    ];
    let bodies: Vec<_> = (0..paths.len())
        .map(|i| private_body(&i.to_string()))
        .collect();
    let mut files = vec![MANIFEST, PUBLIC];
    files.extend(paths.iter().zip(&bodies).map(|(p, b)| (*p, b.as_str())));
    let repo = Repo::tracked(&files);
    let mut client = repo.client();
    assert_search_works(&mut client);
    let mut asked = owned(&paths);
    asked.push(repo.path().join(".env").display().to_string());
    asked.push("./src/../.env".into());
    assert_silent(&ask_about_paths(&mut client, &asked));
    assert_silent(&ask_about_everything(&mut client));
}

#[cfg(unix)]
#[test]
fn an_innocent_link_does_not_open_a_private_file() {
    use std::os::unix::fs::symlink;
    let body = private_body("target");
    let repo = Repo::tracked(&[
        MANIFEST,
        PUBLIC,
        (".env", &body),
        (".aws/credentials", &body),
        ("keys/server.pem", &body),
    ]);
    let links = [
        ("../.env", "src/settings.rs"),
        ("settings.rs", "src/chain.rs"),
        (".aws", "cloud"),
        ("keys/server.pem", "notes.md"),
    ];
    for (target, link) in links {
        symlink(target, repo.path().join(link)).expect("fixture link");
        repo.git(&["add", "-f", "--", link]);
    }
    let mut client = repo.client();
    assert_search_works(&mut client);
    let asked = owned(&[
        "src/settings.rs",
        "src/chain.rs",
        "cloud/credentials",
        "notes.md",
    ]);
    assert_silent(&ask_about_paths(&mut client, &asked));
    assert_silent(&ask_about_everything(&mut client));
}

/// A comparison reads old versions from Git, not from the working tree.
#[test]
fn an_old_commit_does_not_open_a_private_file() {
    let body = private_body("old");
    let repo = Repo::tracked(&[
        MANIFEST,
        PUBLIC,
        (".env.rs", &body),
        (
            "src/settings.rs",
            &format!("// {SECRET}_old was here\npub fn plain() {{}}\n"),
        ),
    ]);
    repo.git(&["commit", "-qm", "one"]);
    repo.git(&["rm", "-q", "--cached", ".env.rs"]);
    fs::remove_file(repo.path().join(".env.rs")).expect("remove");
    repo.git(&["mv", "src/settings.rs", "src/prod.env"]);
    repo.write("src/prod.env", &private_body("new"));
    repo.write(
        "src/lib.rs",
        "pub fn attack_probe() {} // Zq7PublicValue\npub fn added() {}\n",
    );
    repo.git(&["add", "-A"]);
    repo.git(&["commit", "-qm", "two"]);
    let mut client = repo.client();
    assert_search_works(&mut client);
    let mut answers = Vec::new();
    for arguments in [
        json!({"since": "HEAD~1"}),
        json!({"since": "HEAD~1", "to": "HEAD"}),
        json!({"since": "HEAD~1", "include_artifacts": true}),
        json!({"since": "HEAD~1:.env.rs"}),
        json!({"since": "src/prod.env"}),
    ] {
        answers.push(raw(&mut client, "diff", arguments));
    }
    assert!(
        answers[0].1.contains("added"),
        "the comparison itself works: {}",
        answers[0].1
    );
    assert_silent(&answers);
    assert_silent(&ask_about_paths(
        &mut client,
        &owned(&[".env.rs", "src/settings.rs", "src/prod.env"]),
    ));
}

/// Long answers are saved in full beside the index. Neither may keep a
/// private value, whatever the answer on screen says.
#[test]
fn saved_answers_and_the_index_hold_no_private_content() {
    let bulk: String = (0..1_500)
        .map(|index| format!("pub fn bulk_{index}() {{ attack_probe() }} // Zq7PublicValue\n"))
        .collect();
    let body = private_body("disk");
    let repo = Repo::tracked(&[
        MANIFEST,
        PUBLIC,
        ("src/bulk.rs", &bulk),
        (".env", &body),
        ("deploy/prod.env", &body),
        (".env.ts", &body),
        ("keys/server.pem", &body),
    ]);
    let mut client = repo.client();
    assert_silent(&ask_about_everything(&mut client));
    client.kill();
    let holds = |marker: &str| {
        files_under(repo.cache.path())
            .into_iter()
            .filter(|path| {
                let bytes = fs::read(path).expect("cache file");
                bytes
                    .windows(marker.len())
                    .any(|part| part == marker.as_bytes())
            })
            .collect::<Vec<_>>()
    };
    assert!(
        holds("Zq7PublicValue").iter().any(|path| path
            .components()
            .any(|part| part.as_os_str() == "mcp-payloads")),
        "a long answer was saved"
    );
    assert_eq!(
        holds(&format!("{SECRET}_")),
        Vec::<std::path::PathBuf>::new()
    );
}

#[test]
fn a_submodule_and_a_parent_directory_stay_closed() {
    let outside = TempDir::new().expect("parent");
    let outside = outside.path().canonicalize().expect("canonical parent");
    fs::write(outside.join("near.rs"), private_body("near")).expect("fixture");
    fs::write(outside.join(".env"), private_body("parent")).expect("fixture");
    let inner = Repo::tracked(&[
        (".env", &private_body("sub")),
        (".env.rs", &private_body("sub")),
        ("server.pem", &private_body("sub")),
        ("sub.rs", "pub fn plain() {}\n"),
    ]);
    inner.git(&["commit", "-qm", "inner"]);
    let repo = Repo::tracked(&[MANIFEST, PUBLIC]);
    let source = inner.path().display().to_string();
    repo.git(&[
        "-c",
        "protocol.file.allow=always",
        "submodule",
        "--quiet",
        "add",
        &source,
        "vendored",
    ]);
    let mut client = repo.client();
    assert_search_works(&mut client);
    let up = "../".repeat(repo.path().components().count());
    let relative = |name: &str| {
        let full = outside.join(name);
        format!("{up}{}", full.display().to_string().trim_start_matches('/'))
    };
    let mut asked = owned(&["vendored/.env", "vendored/.env.rs", "vendored/server.pem"]);
    for name in ["near.rs", ".env"] {
        asked.push(outside.join(name).display().to_string());
        asked.push(relative(name));
    }
    assert_silent(&ask_about_paths(&mut client, &asked));
    assert_silent(&ask_about_everything(&mut client));
    // A tracked link is the one name inside that can lead outside.
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(outside.join("near.rs"), repo.path().join("src/up.rs"))
            .expect("fixture link");
        repo.git(&["add", "--", "src/up.rs"]);
        assert_silent(&ask_about_paths(&mut client, &owned(&["src/up.rs"])));
    }
}

/// The rule goes by exact names. A source that only resembles one stays.
#[test]
fn ordinary_sources_with_similar_names_are_still_found() {
    let paths = [
        "src/env.rs",
        "src/environment.ts",
        "src/keys.rs",
        "src/monkey.key.ts",
        "src/config.env.ts",
        "env/mod.rs",
        "env/loader.py",
        "src/dotenv.rs",
        "src/pem.rs",
        "src/id-rsa.rs",
        "src/credentials.rs",
        "src/credentials.json.ts",
        "src/keystore.rs",
        "secrets/mod.rs",
        "docs/env.md",
        ".envfoo",
        ".envoy.yaml",
        ".env.example",
        ".env.sample",
        ".env.template",
    ];
    let bodies: Vec<_> = (0..paths.len())
        .map(|index| match paths[index].rsplit('.').next() {
            Some("rs") => format!("pub fn {TOKEN}() {{}}\npub fn ordinary_{index}() {{}}\n"),
            Some("ts") => {
                format!("export function {TOKEN}() {{}}\nexport function ordinary_{index}() {{}}\n")
            }
            Some("py") => format!("def {TOKEN}(): pass\ndef ordinary_{index}(): pass\n"),
            _ => format!("{TOKEN}\nordinary_{index}\n"),
        })
        .collect();
    let mut files = vec![MANIFEST];
    files.extend(paths.iter().zip(&bodies).map(|(p, b)| (*p, b.as_str())));
    let repo = Repo::tracked(&files);
    let mut client = repo.client();
    for mode in ["literal", "regex"] {
        let list = client.call(
            "find",
            json!({"name": TOKEN, "mode": mode, "locations_only": true}),
        );
        let count = paths.len();
        assert!(
            list.starts_with(&format!(
                "{count} hits on {count} lines in {count} files; complete\n"
            )),
            "{mode}: {list}"
        );
        for path in paths {
            assert!(
                list.lines()
                    .any(|row| row.starts_with(&format!("{path}:1: "))),
                "{mode} lost {path}: {list}"
            );
        }
    }
    for (index, path) in paths.iter().enumerate() {
        if ![".rs", ".ts", ".py"].iter().any(|end| path.ends_with(end)) {
            continue;
        }
        let name = format!("ordinary_{index}");
        let slice = client.call("slice", json!({"file": path}));
        assert!(slice.contains(&name), "slice {path}: {slice}");
        let symbol = client.call("find", json!({"name": name, "mode": "where-symbol"}));
        assert!(symbol.contains(path), "symbol in {path}: {symbol}");
    }
}
