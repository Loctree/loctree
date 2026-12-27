//! `impact` follows `paths` aliases of the nearest nested tsconfig.

use std::collections::BTreeSet;

use serde_json::json;

use crate::support::{Client, Repo};

const PATHS: &str = r#"{"compilerOptions":{"paths":{"~/*":["./src/*"]}}}"#;

fn repo() -> Repo {
    Repo::tracked(&[
        ("package.json", "{}\n"),
        ("a/tsconfig.json", PATHS),
        ("b/tsconfig.json", PATHS),
        ("a/src/util.ts", "export function help() { return 1 }\n"),
        ("b/src/util.ts", "export function help() { return 2 }\n"),
        ("a/src/near.ts", "import { help } from \"~/util\"\nhelp()\n"),
        (
            "a/src/deep/er/far.ts",
            "import { help } from \"~/util\"\nhelp()\n",
        ),
        ("a/src/again.ts", "export { help } from \"~/util\"\n"),
        (
            "b/src/other.ts",
            "import { help } from \"~/util\"\nhelp()\n",
        ),
    ])
}

fn consumers(client: &mut Client, file: &str) -> BTreeSet<String> {
    let impact = client.call_json("impact", json!({"file": file}));
    impact["direct_consumers"]["files"]
        .as_array()
        .unwrap_or_else(|| panic!("no consumer list: {impact}"))
        .iter()
        .map(|path| path.as_str().expect("path").to_owned())
        .collect()
}

fn set(paths: &[&str]) -> BTreeSet<String> {
    paths.iter().map(|path| (*path).to_owned()).collect()
}

#[test]
fn two_packages_with_the_same_alias_keep_their_own_consumers() {
    let repo = repo();
    let mut client = repo.client();
    assert_eq!(
        consumers(&mut client, "a/src/util.ts"),
        set(&["a/src/again.ts", "a/src/deep/er/far.ts", "a/src/near.ts"])
    );
    assert_eq!(
        consumers(&mut client, "b/src/util.ts"),
        set(&["b/src/other.ts"])
    );
}

/// The importing files stay byte-identical, so only the config can explain
/// the new answer.
#[test]
fn retargeting_the_alias_moves_the_consumers() {
    let repo = repo();
    repo.write("a/other/util.ts", "export function help() { return 3 }\n");
    repo.git(&["add", "-f", "--", "a/other/util.ts"]);
    assert_eq!(consumers(&mut repo.client(), "a/src/util.ts").len(), 3);
    repo.write("a/tsconfig.json", &PATHS.replace("./src/", "./other/"));
    let mut client = repo.client();
    assert_eq!(consumers(&mut client, "a/src/util.ts"), set(&[]));
    assert_eq!(consumers(&mut client, "a/other/util.ts").len(), 3);
    assert_eq!(
        consumers(&mut client, "b/src/util.ts"),
        set(&["b/src/other.ts"])
    );
}
