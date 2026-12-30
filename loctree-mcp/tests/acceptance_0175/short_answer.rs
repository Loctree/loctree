//! Filters keep the short answer, hints stay short, and gaps stay visible.

use std::collections::BTreeSet;

use serde_json::{Value, json};

use crate::support::{MANIFEST, Repo, lines};

const HITS: usize = 60;
/// Twenty lines of at most about 200 characters, plus counts and a hint.
const SHORT: usize = 5_000;

fn repo() -> Repo {
    let mut callers = String::from("use crate::defs::shared_name;\n");
    for index in 0..HITS {
        callers.push_str(&format!(
            "pub fn caller_{index}() -> usize {{ shared_name({index}) }}\n"
        ));
    }
    Repo::tracked(&[
        MANIFEST,
        ("src/lib.rs", "pub mod callers;\npub mod defs;\n"),
        (
            "src/defs.rs",
            "pub fn shared_name(x: usize) -> usize {\n    x\n}\n",
        ),
        ("src/callers.rs", &callers),
    ])
}

fn with(mode: &str, extra: &Value) -> Value {
    let mut arguments = json!({"name": "shared_name", "mode": mode});
    for (key, value) in extra.as_object().expect("filters") {
        arguments[key] = value.clone();
    }
    arguments
}

#[test]
fn limit_lang_and_file_keep_the_short_answer() {
    let repo = repo();
    let mut client = repo.client();
    for mode in ["symbols", "literal", "regex"] {
        for extra in [
            json!({}),
            json!({"limit": 500}),
            json!({"lang": "rs"}),
            json!({"file": "src/callers.rs"}),
            json!({"limit": 500, "lang": "rs", "file": "src/callers.rs"}),
        ] {
            let raw = client.call("find", with(mode, &extra));
            let found: Value = serde_json::from_str(&raw).expect("preview JSON");
            assert!(raw.len() <= SHORT, "{mode} {extra}: {} bytes", raw.len());
            assert_eq!(lines(&found).len(), 20, "{mode} {extra}: {raw}");
            assert!(found["total"].as_u64() >= Some(HITS as u64), "{raw}");
            assert_eq!(found["truncated"], true, "{mode} {extra}: {raw}");
            assert_eq!(found["complete"], false, "{mode} {extra}: {raw}");
        }
        let one = client.call_json("find", with(mode, &json!({"limit": 1})));
        assert_eq!(lines(&one).len(), 1, "{mode}: {one}");
        assert_eq!(one["truncated"], true, "{mode}: {one}");
    }
}

/// Follow the printed hint literally until it stops. Every page stays
/// inside the same bound and the pages add up to the complete list.
#[test]
fn following_the_hint_stays_short_and_reaches_every_hit() {
    let repo = repo();
    let mut client = repo.client();
    for mode in ["literal", "regex"] {
        let mut arguments = with(mode, &json!({}));
        let mut seen = BTreeSet::new();
        for _ in 0..10 {
            let raw = client.call("find", arguments.clone());
            assert!(raw.len() <= SHORT, "{mode}: {} bytes", raw.len());
            let page: Value = serde_json::from_str(&raw).expect("preview JSON");
            for line in lines(&page) {
                assert!(seen.insert(line.clone()), "{mode}: repeated {line}");
            }
            assert_eq!(page["complete"], false, "a page is not the whole: {raw}");
            let hint = page["hint"].as_str().expect("a cut answer has a hint");
            for long in ["full=true", "limit=5", "group_by_file"] {
                assert!(!hint.contains(long), "{mode}: {hint}");
            }
            let Some(rest) = hint.strip_prefix("Next: offset=") else {
                break;
            };
            let next: String = rest.chars().take_while(char::is_ascii_digit).collect();
            let one = client.call(
                "find",
                with(
                    mode,
                    &json!({"limit": 1, "offset": next.parse::<u64>().unwrap()}),
                ),
            );
            assert!(one.len() < raw.len(), "{mode}: limit=1 must be shorter");
            arguments["offset"] = json!(next.parse::<u64>().expect("offset"));
        }
        let total = client.call_json("find", with(mode, &json!({})))["total"].clone();
        assert_eq!(total, seen.len(), "{mode}: pages must cover the total");
    }
}

/// One binary file left out of the text scan, next to one real hit.
fn repo_with_a_gap() -> Repo {
    Repo::tracked(&[
        MANIFEST,
        ("src/lib.rs", "pub fn gap_probe() {}\n"),
        ("data/blob.dat", "gap_probe\0binary\n"),
    ])
}

#[test]
fn a_skipped_tracked_file_is_reported_with_and_without_filters() {
    let repo = repo_with_a_gap();
    let mut client = repo.client();
    for mode in ["literal", "regex"] {
        for extra in [json!({}), json!({"limit": 5})] {
            for name in ["gap_probe", "absent_gap_probe"] {
                let mut arguments = with(mode, &extra);
                arguments["name"] = json!(name);
                let found = client.call_json("find", arguments);
                assert_eq!(found["complete"], true, "{mode} {name}: {found}");
                assert_eq!(found["skipped"]["binary"], 1, "{mode} {name}: {found}");
                assert_eq!(found["hint"], "complete for text", "{mode} {name}: {found}");
                assert_eq!(
                    found["skipped"]["tracked_not_scanned"], 1,
                    "{mode} {name}: {found}"
                );
            }
        }
    }
}

const LISTED: &str = "list_probe";

/// The list a reader can count in the fixture itself: each line holding the
/// name once, with `x2` when it holds the name twice.
fn listed_rows(files: &[(&str, &str)]) -> (usize, BTreeSet<String>) {
    let mut hits = 0;
    let mut rows = BTreeSet::new();
    for (path, body) in files {
        for (index, line) in body.lines().enumerate() {
            let count = line.matches(LISTED).count();
            hits += count;
            let times = match count {
                0 => continue,
                1 => String::new(),
                many => format!(" x{many}"),
            };
            rows.insert(format!("{path}:{}: {}{times}", index + 1, line.trim()));
        }
    }
    (hits, rows)
}

/// The rows must be exactly the expected ones: none lost, none repeated.
fn assert_rows<'a>(rows: impl Iterator<Item = &'a str>, expected: &BTreeSet<String>) {
    let mut seen = BTreeSet::new();
    for row in rows {
        assert!(seen.insert(row.to_owned()), "repeated row: {row}");
    }
    let lost: Vec<_> = expected.difference(&seen).take(5).collect();
    let extra: Vec<_> = seen.difference(expected).take(5).collect();
    assert!(
        lost.is_empty() && extra.is_empty(),
        "lost {lost:?}, not expected {extra:?}"
    );
}

fn list(client: &mut crate::support::Client, mode: &str) -> String {
    client.call(
        "find",
        json!({"name": LISTED, "mode": mode, "locations_only": true}),
    )
}

#[test]
fn plain_locations_list_every_hit() {
    let mut callers = String::from("use crate::defs::list_probe;\n");
    for index in 0..HITS {
        callers.push_str(&match index % 3 {
            0 => format!("pub fn twice_{index}() {{ list_probe(); list_probe() }}\n"),
            1 => "    list_probe();\n".to_owned(),
            _ => format!("pub fn once_{index}() {{ list_probe() }}\n\n"),
        });
    }
    let files = [
        MANIFEST,
        ("src/lib.rs", "pub mod callers;\npub mod defs;\n"),
        ("src/defs.rs", "pub fn list_probe() {}\n"),
        ("src/callers.rs", callers.as_str()),
        // The same text in another file is another place.
        ("notes/callers.md", "    list_probe();\n"),
    ];
    let (hits, expected) = listed_rows(&files);
    let whole = Repo::tracked(&files);
    let header = format!("{hits} hits on {} lines in 3 files", expected.len());
    assert!(hits > expected.len(), "some lines hold two hits");
    let mut client = whole.client();
    for mode in ["literal", "regex"] {
        let raw = list(&mut client, mode);
        let mut rows = raw.lines();
        assert_eq!(
            rows.next(),
            Some(format!("{header}; complete").as_str()),
            "{mode}"
        );
        assert_rows(rows, &expected);
    }

    let gaps = [
        ("data/blob.dat", "list_probe\0binary\n"),
        ("deploy/prod.env", "list_probe=1\n"),
    ];
    let partial = Repo::tracked(&[&files[..], &gaps].concat());
    let mut client = partial.client();
    for mode in ["literal", "regex"] {
        let raw = list(&mut client, mode);
        let mut rows = raw.lines();
        let first = rows.next().unwrap_or_default();
        assert!(
            first.starts_with(&format!("{header}; complete; not searched on purpose ")),
            "{mode}: {first}"
        );
        for gap in [
            "not searched on purpose 1 files (binary file): data/blob.dat",
            "not searched on purpose 1 files (protected filename): deploy/prod.env",
        ] {
            assert!(first.contains(gap), "{mode}: {gap} not in {first}");
        }
        assert_rows(rows, &expected);
    }
}

/// A list too long for one answer keeps its totals and loses no row.
#[test]
fn an_oversized_list_is_saved_whole() {
    let body: String = (0..2_000)
        .map(|index| format!("pub fn caller_{index}() {{ list_probe() }}\n"))
        .collect();
    let files = [MANIFEST, ("src/lib.rs", body.as_str())];
    let (hits, expected) = listed_rows(&files);
    let repo = Repo::tracked(&files);
    let mut client = repo.client();
    let raw = list(&mut client, "literal");
    let header = format!(
        "{hits} hits on {} lines in 1 files; complete",
        expected.len()
    );
    let path = raw
        .strip_prefix(&format!("{header}; full list saved to "))
        .unwrap_or_else(|| panic!("{}", raw.chars().take(300).collect::<String>()));
    let saved = std::fs::read_to_string(path.trim()).expect("the saved list");
    let mut rows = saved.lines();
    assert_eq!(rows.next(), Some(header.as_str()));
    assert_rows(rows, &expected);
}

#[test]
fn plain_locations_disclose_a_skipped_tracked_file() {
    let repo = repo_with_a_gap();
    let mut client = repo.client();
    for name in ["gap_probe", "absent_gap_probe"] {
        let raw = client.call(
            "find",
            json!({"name": name, "mode": "literal", "locations_only": true}),
        );
        assert!(
            raw.lines()
                .next()
                .unwrap_or_default()
                .ends_with("; complete for text; 1 binary file not searched"),
            "{name}: the list hides that a tracked file was not read: {raw:?}"
        );
    }
}

#[test]
fn text_absence_trust_distinguishes_private_paths_and_decode_failures() {
    let repo = Repo::tracked(&[
        MANIFEST,
        ("src/lib.rs", "pub fn present_probe() {}\n"),
        ("deploy/.env", "PRIVATE_MARKER=outside_probe\n"),
    ]);
    let mut client = repo.client();
    for mode in ["literal", "regex"] {
        let reply = client.call_json("find", json!({"name": "outside_probe", "mode": mode}));
        assert_eq!(reply["total"], 0, "{reply}");
        assert_eq!(reply["complete"], true, "{reply}");
        assert_eq!(reply["absence_trustworthy_for_scanned"], true, "{reply}");
        assert_eq!(reply["absolute_absence_trustworthy"], false, "{reply}");
        assert_eq!(
            reply["skipped"]["private"]["example"], "deploy/.env",
            "{reply}"
        );
        assert!(!reply.to_string().contains("PRIVATE_MARKER"), "{reply}");
    }

    // A tracked supplemental candidate must be accounted for even when its
    // contents cannot be decoded and the rest of the snapshot is readable.
    std::fs::write(repo.path().join("broken.conf"), [0xff]).unwrap();
    repo.git(&["add", "broken.conf"]);
    for mode in ["literal", "regex"] {
        let reply = client.call_json(
            "find",
            json!({"name": "outside_probe", "mode": mode, "full": true}),
        );
        let trust = &reply[format!("{mode}_trust")];
        assert_eq!(trust["absence_trustworthy_for_scanned"], false, "{reply}");
        assert_eq!(
            reply["matches"]["universe"]["scan_complete"], false,
            "{reply}"
        );
        let coverage = reply["matches"]["coverage_line"].as_str().unwrap();
        assert!(
            coverage.contains("Could not read: 1 file (broken.conf)"),
            "{reply}"
        );
    }
}
