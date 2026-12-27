//! Two stdio clients on one cold checkout share one scan.

use std::time::Duration;

use serde_json::{Value, json};

use crate::support::{MANIFEST, Repo};

const MODULES: usize = 250;

/// Large enough that the first scan is still running when the second
/// client asks, small enough for a debug build.
fn repo() -> Repo {
    let mut files = vec![(MANIFEST.0.to_owned(), MANIFEST.1.to_owned())];
    let mut root = String::from("pub fn cold_probe() {}\n");
    for module in 0..MODULES {
        root.push_str(&format!("pub mod m{module};\n"));
        let next = (module + 1) % MODULES;
        let mut body = String::new();
        for item in 0..25 {
            body.push_str(&format!(
                "pub fn f{module}_{item}(a: usize) -> usize {{ crate::m{next}::f{next}_{item}(a) }}\n"
            ));
        }
        files.push((format!("src/m{module}.rs"), body));
    }
    files.push(("src/lib.rs".to_owned(), root));
    let repo = Repo::tracked(&[]);
    for (path, body) in &files {
        repo.write(path, body);
    }
    repo.git(&["add", "-f", "--", "Cargo.toml", "src"]);
    repo
}

fn assert_found(raw: &str) {
    let found: Value = serde_json::from_str(raw).unwrap_or_else(|e| panic!("{e}: {raw}"));
    assert_eq!(found["total"], 1, "{raw}");
}

/// A later client must read the published database without scanning and see
/// the first and the last module with their edges.
fn assert_whole_database(repo: &Repo) {
    let mut reader = repo.client();
    assert_found(&reader.call("find", json!({"name": "cold_probe"})));
    for module in [0, MODULES - 1] {
        let name = format!("f{module}_24");
        let found = reader.call_json("find", json!({"name": name}));
        assert!(found["total"].as_u64() >= Some(1), "{name}: {found}");
    }
    let view = reader.call_json("repo-view", json!({}));
    assert_eq!(
        view["summary"]["files"],
        MODULES + 2,
        "every source file and the manifest: {view}"
    );
    assert_eq!(reader.scans(), 0, "the published database is reused");
}

#[test]
fn two_cold_clients_both_answer_after_one_scan() {
    let repo = repo();
    let mut first = repo.client();
    let mut second = repo.client();
    let one = first.post("find", json!({"name": "cold_probe"}));
    let two = second.post("find", json!({"name": "cold_probe"}));
    assert_found(&first.text(one));
    assert_found(&second.text(two));
    assert_eq!(
        first.scans() + second.scans(),
        1,
        "one full scan for both\n{}\n{}",
        first.log(),
        second.log()
    );
    assert_whole_database(&repo);
}

#[test]
fn the_second_client_takes_over_when_the_first_is_killed_mid_scan() {
    let repo = repo();
    let mut first = repo.client();
    let one = first.post("find", json!({"name": "cold_probe"}));
    first.wait_for_scan();
    let mut second = repo.client();
    let two = second.post("find", json!({"name": "cold_probe"}));
    assert!(
        second.try_answer(two, Duration::from_millis(200)).is_none(),
        "the second client answered before the scan could finish"
    );
    assert!(
        first.try_answer(one, Duration::ZERO).is_none(),
        "the first client must still be scanning when it is killed"
    );
    first.kill();
    assert_found(&second.text(two));
    assert_eq!(
        second.scans(),
        1,
        "the survivor scans once: {}",
        second.log()
    );
    assert_whole_database(&repo);
}
