//! Git-tracked hidden text is searchable. Environment and ignored files
//! are not, in any search mode or output form.

use serde_json::{Value, json};

use crate::support::{MANIFEST, Repo};

const TOKEN: &str = "visibility_probe";
/// Follows the token on the same line of files that must stay hidden.
const CONTENT: &str = "PRIVATE_FIXTURE_CONTENT";

const SOURCE: (&str, &str) = ("src/lib.rs", "pub fn visibility_probe() {}\n");

/// Every way `find` can answer a text query.
fn searches() -> Vec<Value> {
    let mut searches = Vec::new();
    for mode in ["literal", "regex"] {
        for extra in ["", "full", "group_by_file", "locations_only", "count_only"] {
            let mut arguments = json!({"name": TOKEN, "mode": mode});
            if !extra.is_empty() {
                arguments[extra] = json!(true);
            }
            searches.push(arguments);
        }
    }
    searches.push(json!({"name": TOKEN}));
    searches.push(json!({"name": TOKEN, "full": true}));
    searches
}

/// Paths whose own `path:line` hit or content reached the caller. A path
/// alone may appear as an example of a skipped file; its text may not.
fn exposed<'a>(repo: &Repo, paths: &[&'a str]) -> Vec<&'a str> {
    let mut client = repo.client();
    let mut hits = std::collections::BTreeSet::new();
    let mut content_seen = false;
    for arguments in searches() {
        content_seen |= client.call("find", arguments).contains(CONTENT);
    }
    let full = client.call_json(
        "find",
        json!({"name": TOKEN, "mode": "literal", "full": true, "limit": 500}),
    );
    for hit in full["matches"]["occurrences"].as_array().expect("hits") {
        hits.insert(hit["file"].as_str().expect("file").to_owned());
    }
    assert!(hits.contains(SOURCE.0), "the search itself works: {full}");
    let exposed: Vec<_> = paths
        .iter()
        .copied()
        .filter(|path| hits.contains(*path))
        .collect();
    assert!(
        !(content_seen && exposed.is_empty()),
        "hidden content was returned without a matching path"
    );
    exposed
}

#[test]
fn tracked_text_under_hidden_directories_is_found() {
    let hidden = [
        ".tools/probe.rs",
        ".environment.ts",
        "src/.env.d.ts",
        ".github/workflows/ci.yml",
        ".notes/readme.md",
    ];
    let line = format!("// {TOKEN}\n");
    let files: Vec<_> = hidden.iter().map(|path| (*path, line.as_str())).collect();
    let repo = Repo::tracked(&[&[MANIFEST, SOURCE][..], &files].concat());
    let mut client = repo.client();
    for mode in ["literal", "regex"] {
        let raw = client.call("find", json!({"name": TOKEN, "mode": mode}));
        for path in hidden {
            assert!(raw.contains(&format!("{path}:1")), "{mode} {path}: {raw}");
        }
    }
}

fn repo_with_private(paths: &[&str]) -> Repo {
    let line = format!("{TOKEN}={CONTENT}\n");
    let files: Vec<_> = paths.iter().map(|path| (*path, line.as_str())).collect();
    Repo::tracked(&[&[MANIFEST, SOURCE][..], &files].concat())
}

#[test]
fn tracked_dot_env_files_stay_out_of_every_answer() {
    let paths = [
        ".env",
        ".env.local",
        ".env.production",
        "app/.env",
        "app/deep/.env.test",
        ".hidden/.env",
    ];
    let repo = repo_with_private(&paths);
    assert_eq!(exposed(&repo, &paths), Vec::<&str>::new());
}

#[test]
fn untracked_and_ignored_files_stay_out_of_every_answer() {
    let paths = [
        ".env",
        "ignored/plain.txt",
        ".private/note.md",
        "local.log",
        "kept-out/tracked.md",
    ];
    let repo = Repo::tracked(&[
        MANIFEST,
        SOURCE,
        (".gitignore", ".env\nignored/\n.private/\n*.log\n"),
        (".loctignore", "kept-out/\n"),
    ]);
    for path in paths {
        repo.write(path, &format!("{TOKEN}={CONTENT}\n"));
    }
    repo.git(&["add", "-f", "--", "kept-out/tracked.md"]);
    assert_eq!(exposed(&repo, &paths), Vec::<&str>::new());
}

#[test]
fn environment_files_with_other_names_stay_out_of_every_answer() {
    let paths = [
        "prod.env",
        "config/secrets.env",
        ".env-foo",
        ".env_foo",
        "docs/prod.env.md",
        "src/id_rsa.rs",
        ".Env.Local",
        "upper/.ENV",
    ];
    let repo = repo_with_private(&paths);
    assert_eq!(exposed(&repo, &paths), Vec::<&str>::new());
}

#[test]
fn credential_stores_stay_out_of_every_answer() {
    let paths = [
        ".netrc",
        ".git-credentials",
        ".aws/credentials",
        ".docker/config.json",
        "certs/server.pem",
    ];
    let repo = repo_with_private(&paths);
    assert_eq!(exposed(&repo, &paths), Vec::<&str>::new());
}
