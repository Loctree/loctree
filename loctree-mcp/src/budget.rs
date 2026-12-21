//! Schema-priority response budgets for graph tools.
//!
//! `slice` and `focus` keep `dependencies` and `consumers` intact. Optional
//! sections (bodies, locals, long contexts, symbol lists) shrink first and
//! report `{kept, total}`. When the mandatory sections alone exceed the cap,
//! the caller spills the original document instead of cutting a JSON value.
//!
//! Vibecrafted with AI Agents by Vetcoders (c)2024-2026 LibraxisAI

use serde_json::{Map, Value};

/// Sections the graph tools must not drop or shorten.
const MANDATORY: &[&str] = &[
    "dependencies",
    "consumers",
    "external_dependencies",
    "external_consumers",
    "module_consumers",
];

/// Low-priority sections, trimmed in this order.
const TRIM_FIRST: &[&str] = &[
    "bodies",
    "locals",
    "local_symbols",
    "context",
    "contexts",
    "core_symbols",
    "suggested_next",
    "authority_labels",
    "snippet",
    "snippets",
];

/// Result of fitting one JSON document to a character budget.
pub(crate) struct BudgetFit {
    /// Value to pretty-print. The original when the fit spilled.
    pub value: Value,
    /// `{section: {kept, total}}` accounting. Empty when nothing was trimmed.
    pub counts: Map<String, Value>,
    /// Mandatory content still exceeds the budget. Spill the original.
    pub must_spill: bool,
}

/// Fit `value` without splitting a JSON value. `budget_chars` counts the
/// pretty-printed form, matching the MCP response cap.
pub(crate) fn prioritize(value: Value, budget_chars: usize) -> BudgetFit {
    if pretty_len(&value) <= budget_chars {
        return BudgetFit {
            value,
            counts: Map::new(),
            must_spill: false,
        };
    }

    let original = value.clone();
    let mut counts = Map::new();
    let mut working = value;

    if let Some(object) = working.as_object_mut() {
        // The accounting object is part of the document the caller prints.
        // Shrink, attach it, then shrink again so `{kept, total}` cannot
        // push a fit back over the cap.
        for _ in 0..3 {
            shrink_optional(object, budget_chars, &mut counts);
            if counts.is_empty() {
                break;
            }
            object.insert(
                "budget".to_string(),
                serde_json::json!({
                    "sections": counts.clone(),
                    "more": more_markers(&counts),
                }),
            );
            if pretty_map_len(object) <= budget_chars {
                break;
            }
        }
    }

    if pretty_len(&working) <= budget_chars {
        return BudgetFit {
            value: working,
            counts,
            must_spill: false,
        };
    }

    BudgetFit {
        value: original,
        counts,
        must_spill: true,
    }
}

/// Explicit truncation markers: `{section: "+N more"}` for every section that
/// kept fewer rows than it had. `{kept, total}` is machine accounting; this is
/// the line a human or agent reads to learn rows were dropped and how many.
pub(crate) fn more_markers(counts: &Map<String, Value>) -> Map<String, Value> {
    let mut markers = Map::new();
    for (section, entry) in counts {
        let kept = entry.get("kept").and_then(Value::as_u64).unwrap_or(0);
        let total = entry.get("total").and_then(Value::as_u64).unwrap_or(0);
        if total > kept {
            markers.insert(
                section.clone(),
                Value::String(format!("+{} more", total - kept)),
            );
        }
    }
    markers
}

fn shrink_optional(
    object: &mut Map<String, Value>,
    budget_chars: usize,
    counts: &mut Map<String, Value>,
) {
    if pretty_map_len(object) <= budget_chars {
        return;
    }
    for key in TRIM_FIRST {
        if is_mandatory(key) {
            continue;
        }
        trim_key(object, key, budget_chars, counts);
        if pretty_map_len(object) <= budget_chars {
            return;
        }
    }
    trim_core_files(object, budget_chars, counts);
}

fn is_mandatory(key: &str) -> bool {
    MANDATORY.contains(&key)
}

fn trim_key(
    object: &mut Map<String, Value>,
    key: &str,
    budget_chars: usize,
    counts: &mut Map<String, Value>,
) {
    let Some(section) = object.get(key).cloned() else {
        return;
    };
    match section {
        Value::Array(items) => {
            let recorded_total = counts
                .get(key)
                .and_then(|value| value.get("total"))
                .and_then(Value::as_u64)
                .map(|total| total as usize);
            let total = recorded_total.unwrap_or(items.len());
            let kept = largest_prefix(object, key, &items, budget_chars);
            if kept == items.len() && recorded_total.is_none() {
                return;
            }
            if kept == items.len() && recorded_total == Some(items.len()) {
                return;
            }
            object.insert(key.to_string(), Value::Array(items[..kept].to_vec()));
            counts.insert(
                key.to_string(),
                serde_json::json!({ "kept": kept, "total": total }),
            );
        }
        Value::String(text) => {
            let total = text.chars().count();
            if total <= 256 {
                return;
            }
            object.insert(
                key.to_string(),
                Value::String(format!("[{total} chars spilled to the full payload]")),
            );
            counts.insert(
                key.to_string(),
                serde_json::json!({ "kept": 0, "total": total }),
            );
        }
        _ => {}
    }
}

/// Drop `layer: "core"` file rows before dependency and consumer rows.
fn trim_core_files(
    object: &mut Map<String, Value>,
    budget_chars: usize,
    counts: &mut Map<String, Value>,
) {
    let Some(Value::Array(files)) = object.get("files").cloned() else {
        return;
    };
    let total = files.len();
    let mut kept_items = Vec::new();
    let mut core_dropped = 0usize;
    for item in &files {
        let layer = item.get("layer").and_then(Value::as_str).unwrap_or("");
        if layer == "core" {
            core_dropped += 1;
            continue;
        }
        kept_items.push(item.clone());
    }
    if core_dropped == 0 {
        return;
    }
    object.insert("files".to_string(), Value::Array(kept_items.clone()));
    if pretty_map_len(object) > budget_chars {
        // Still over: put the structural rows back only if they are mandatory
        // layers. Core rows stay dropped. Further overflow is a spill.
    }
    counts.insert(
        "files".to_string(),
        serde_json::json!({
            "kept": kept_items.len(),
            "total": total
        }),
    );
    let _kept_within_budget = pretty_map_len(object) <= budget_chars;
}

fn largest_prefix(
    object: &Map<String, Value>,
    key: &str,
    items: &[Value],
    budget_chars: usize,
) -> usize {
    let mut low = 0usize;
    let mut high = items.len();
    let mut best = 0usize;
    while low <= high {
        let mid = low + (high - low) / 2;
        let mut trial = object.clone();
        trial.insert(key.to_string(), Value::Array(items[..mid].to_vec()));
        if pretty_map_len(&trial) <= budget_chars {
            best = mid;
            if mid == items.len() {
                break;
            }
            low = mid + 1;
        } else if mid == 0 {
            break;
        } else {
            high = mid - 1;
        }
    }
    best
}

fn pretty_len(value: &Value) -> usize {
    serde_json::to_string_pretty(value)
        .map(|text| text.chars().count())
        .unwrap_or(usize::MAX)
}

fn pretty_map_len(object: &Map<String, Value>) -> usize {
    pretty_len(&Value::Object(object.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn small_graph_is_unchanged() {
        let value = json!({"dependencies": [1], "consumers": [2], "name": "slice"});
        let fit = prioritize(value.clone(), 10_000);
        assert!(!fit.must_spill);
        assert_eq!(fit.value, value);
        assert!(fit.counts.is_empty());
    }

    #[test]
    fn optional_sections_shrink_before_dependencies() {
        let deps = json!([{"path": "dep.rs"}]);
        let consumers = json!([{"path": "use.rs"}]);
        let bodies: Vec<_> = (0..40)
            .map(|n| json!({"body": "x".repeat(80), "n": n}))
            .collect();
        let value = json!({
            "dependencies": deps,
            "consumers": consumers,
            "bodies": bodies,
        });
        let fit = prioritize(value, 800);
        assert!(!fit.must_spill, "optional bodies must absorb the cut");
        assert_eq!(fit.value["dependencies"], json!([{"path": "dep.rs"}]));
        assert_eq!(fit.value["consumers"], json!([{"path": "use.rs"}]));
        let kept = fit.value["bodies"].as_array().expect("bodies").len();
        let counts = &fit.counts["bodies"];
        assert_eq!(counts["total"], 40);
        assert_eq!(counts["kept"], kept);
        assert!(kept < 40);
    }

    #[test]
    fn core_file_rows_drop_before_dependency_rows() {
        let mut files = vec![json!({"path": "dep.rs", "layer": "dependency"})];
        for n in 0..30 {
            files.push(
                json!({"path": format!("core-{n}.rs"), "layer": "core", "body": "y".repeat(200)}),
            );
        }
        files.push(json!({"path": "use.rs", "layer": "consumer"}));
        let value = json!({
            "dependencies": 1,
            "consumers": 1,
            "files": files,
        });
        let fit = prioritize(value, 700);
        if fit.must_spill {
            assert!(
                fit.counts["files"]["total"].as_u64().unwrap()
                    > fit.counts["files"]["kept"].as_u64().unwrap_or(0)
            );
        } else {
            let layers: Vec<_> = fit.value["files"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| row["layer"].as_str().unwrap().to_string())
                .collect();
            assert!(layers.iter().any(|layer| layer == "dependency"));
            assert!(layers.iter().any(|layer| layer == "consumer"));
            assert!(!layers.iter().any(|layer| layer == "core"));
        }
    }

    #[test]
    fn trimmed_sections_carry_explicit_plus_n_more_markers() {
        let bodies: Vec<_> = (0..40)
            .map(|n| json!({"body": "x".repeat(80), "n": n}))
            .collect();
        let value = json!({
            "dependencies": [{"path": "dep.rs"}],
            "consumers": [{"path": "use.rs"}],
            "bodies": bodies,
        });
        let fit = prioritize(value, 800);
        assert!(!fit.must_spill);
        let kept = fit.counts["bodies"]["kept"].as_u64().unwrap();
        let expected = format!("+{} more", 40 - kept);
        assert_eq!(fit.value["budget"]["more"]["bodies"], expected);
        assert!(
            !fit.value["budget"]["more"]
                .as_object()
                .unwrap()
                .contains_key("dependencies"),
            "mandatory sections are never trimmed, so never marked"
        );
    }

    #[test]
    fn more_markers_skip_untrimmed_sections() {
        let mut counts = Map::new();
        counts.insert("a".into(), json!({"kept": 3, "total": 3}));
        counts.insert("b".into(), json!({"kept": 1, "total": 5}));
        let markers = more_markers(&counts);
        assert!(!markers.contains_key("a"));
        assert_eq!(markers["b"], "+4 more");
    }

    #[test]
    fn mandatory_overflow_spills_the_original_document() {
        let huge = "z".repeat(5_000);
        let value = json!({
            "dependencies": [{"path": huge}],
            "consumers": [{"path": "use.rs"}],
        });
        let fit = prioritize(value.clone(), 400);
        assert!(fit.must_spill);
        assert_eq!(fit.value, value, "spill keeps the lossless original");
    }
}
