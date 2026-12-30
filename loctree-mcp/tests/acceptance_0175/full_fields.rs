//! `full=true` keeps every field that 0.17.4 returned.

use std::collections::BTreeSet;

use serde_json::{Value, json};

use crate::support::{MANIFEST, Repo};

/// `<mode> <query> <field path>` rows recorded from the 0.17.4 server on
/// this fixture. `[]` stands for any array element.
const RECORDED: &str = include_str!("full_fields_0174.list");

fn field_paths(value: &Value, prefix: &str, paths: &mut BTreeSet<String>) {
    match value {
        Value::Object(fields) => {
            for (name, field) in fields {
                let path = format!("{prefix}.{name}");
                field_paths(field, &path, paths);
                paths.insert(path);
            }
        }
        Value::Array(items) => {
            for item in items {
                field_paths(item, &format!("{prefix}[]"), paths);
            }
        }
        _ => {}
    }
}

fn observed() -> BTreeSet<String> {
    let mut callers = String::from("use crate::helper;\n");
    for index in 0..30 {
        callers.push_str(&format!(
            "pub fn q{index}(helper: usize) -> usize {{ helper }}\n"
        ));
    }
    callers.push_str("pub fn run() -> usize { helper(1) }\n");
    let repo = Repo::tracked(&[
        MANIFEST,
        (
            "src/lib.rs",
            "pub mod m;\npub fn helper(a: usize) -> usize {\n    a\n}\n",
        ),
        ("src/m.rs", &callers),
    ]);
    let mut client = repo.client();
    let mut rows = BTreeSet::new();
    for mode in ["symbols", "literal", "regex", "discover"] {
        for name in ["helper", "absent_name"] {
            for extra in [json!({}), json!({"limit": 25}), json!({"lang": "rs"})] {
                let mut arguments = json!({"name": name, "mode": mode, "full": true});
                for (key, value) in extra.as_object().expect("filters") {
                    arguments[key] = value.clone();
                }
                let mut paths = BTreeSet::new();
                field_paths(&client.call_json("find", arguments), "", &mut paths);
                let tag = extra.as_object().and_then(|e| e.keys().next().cloned());
                let tag = tag.unwrap_or_else(|| "plain".into());
                rows.extend(
                    paths
                        .iter()
                        .map(|path| format!("{mode} {name} {tag} {path}")),
                );
            }
        }
    }
    rows
}

#[test]
fn full_true_returns_every_field_recorded_from_0174() {
    let observed = observed();
    let recorded: BTreeSet<String> = RECORDED.lines().map(str::to_owned).collect();
    assert!(recorded.len() > 500, "the recording is not empty");
    let missing: Vec<_> = recorded
        .difference(&observed)
        // The array still exists; a complete zero contains no next search.
        .filter(|row| !(row.contains(" absent_name ") && row.contains(".matches.suggested_next[]")))
        .collect();
    assert!(
        missing.is_empty(),
        "missing {}: {missing:#?}",
        missing.len()
    );
}

/// Writes the recording. Run it with the released 0.17.4 server only.
#[test]
#[ignore = "recorder: needs LOCTREE_MCP_ACCEPTANCE_BIN and LOCTREE_MCP_ACCEPTANCE_RECORD"]
fn record_full_fields() {
    let target = std::env::var_os("LOCTREE_MCP_ACCEPTANCE_RECORD").expect("output path");
    let rows: Vec<_> = observed().into_iter().collect();
    std::fs::write(target, rows.join("\n") + "\n").expect("write recording");
}
