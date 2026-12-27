//! An exact definition comes before longer names that share its prefix.

use serde_json::json;

use crate::support::{MANIFEST, Repo, lines};

fn repo() -> Repo {
    let mut decoys = String::new();
    for index in 0..30 {
        decoys.push_str(&format!("pub fn load_config_{index}() {{}}\n"));
    }
    decoys.push_str("pub fn load_configuration() {}\n");
    Repo::tracked(&[
        MANIFEST,
        ("src/lib.rs", "pub mod aaa;\npub mod zzz;\n"),
        ("src/aaa.rs", &decoys),
        (
            "src/zzz.rs",
            "pub fn load_config(x: usize) -> usize {\n    x + 41\n}\n",
        ),
    ])
}

#[test]
fn exact_name_beats_thirty_longer_names_in_an_earlier_file() {
    let repo = repo();
    let mut client = repo.client();
    for arguments in [
        json!({"name": "load_config"}),
        json!({"name": "load_config", "limit": 1}),
        json!({"name": "load_config", "lang": "rs"}),
        json!({"name": "load_config", "mode": "symbols", "limit": 500}),
    ] {
        let found = client.call_json("find", arguments.clone());
        assert!(
            lines(&found)[0].starts_with("src/zzz.rs:1:"),
            "{arguments}: {found}"
        );
        assert_eq!(found["exact_definition"]["file"], "src/zzz.rs", "{found}");
        assert_eq!(found["exact_definition"]["line"], 1, "{found}");
        assert!(
            found["exact_definition"]["source"]
                .as_str()
                .is_some_and(|source| source.contains("x + 41")),
            "the short body travels with the answer: {found}"
        );
    }
}

#[test]
fn a_prefix_match_is_never_presented_as_the_exact_definition() {
    let repo = repo();
    let mut client = repo.client();
    let found = client.call_json("find", json!({"name": "load_conf"}));
    assert!(found.get("exact_definition").is_none(), "{found}");
    assert!(!lines(&found).is_empty(), "{found}");
}
