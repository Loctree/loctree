//! Per-rule diagnostic severity. High-confidence findings are the default
//! publication set. A client can override one rule code from
//! `initializationOptions` without turning the keystroke path back on.

use std::collections::HashMap;

use serde_json::Value;
use tower_lsp::lsp_types::DiagnosticSeverity;

#[derive(Debug, Clone)]
pub struct SeverityPolicy {
    pub high_confidence_only: bool,
    pub overrides: HashMap<String, DiagnosticSeverity>,
}

impl Default for SeverityPolicy {
    fn default() -> Self {
        Self {
            high_confidence_only: true,
            overrides: HashMap::new(),
        }
    }
}

impl SeverityPolicy {
    /// `None` drops the diagnostic. High-confidence-only is the default,
    /// so a low-confidence finding stays quiet unless the client opts in.
    pub fn resolve(
        &self,
        code: &str,
        default_severity: DiagnosticSeverity,
        high_confidence: bool,
    ) -> Option<DiagnosticSeverity> {
        if self.high_confidence_only && !high_confidence {
            return None;
        }
        Some(
            self.overrides
                .get(code)
                .copied()
                .unwrap_or(default_severity),
        )
    }
}

pub fn policy_from_options(options: Option<&Value>) -> SeverityPolicy {
    let mut policy = SeverityPolicy::default();
    let Some(options) = options else {
        return policy;
    };
    if let Some(flag) = lookup_bool(options, &["loctree", "diagnostics", "highConfidenceOnly"]) {
        policy.high_confidence_only = flag;
    }
    if let Some(table) = lookup_object(options, &["loctree", "diagnostics", "severity"]) {
        for (code, value) in table {
            if let Some(severity) = value.as_str().and_then(parse_severity) {
                policy.overrides.insert(code, severity);
            }
        }
    }
    policy
}

fn parse_severity(value: &str) -> Option<DiagnosticSeverity> {
    match value.trim().to_ascii_lowercase().as_str() {
        "error" => Some(DiagnosticSeverity::ERROR),
        "warning" => Some(DiagnosticSeverity::WARNING),
        "information" | "info" => Some(DiagnosticSeverity::INFORMATION),
        "hint" => Some(DiagnosticSeverity::HINT),
        _ => None,
    }
}

fn lookup_bool(value: &Value, path: &[&str]) -> Option<bool> {
    lookup(value, path)
        .and_then(|item| item.as_bool())
        .or_else(|| value.get(path.join(".")).and_then(|item| item.as_bool()))
}

fn lookup_object(value: &Value, path: &[&str]) -> Option<HashMap<String, Value>> {
    let nested = lookup(value, path).and_then(|item| item.as_object());
    let flat = value
        .as_object()
        .map(|map| {
            let prefix = format!("{}.", path.join("."));
            map.iter()
                .filter_map(|(key, item)| {
                    key.strip_prefix(&prefix)
                        .map(|code| (code.to_string(), item.clone()))
                })
                .collect::<HashMap<_, _>>()
        })
        .filter(|map| !map.is_empty());
    match (nested, flat) {
        (Some(nested), Some(flat)) => {
            let mut merged: HashMap<String, Value> = nested
                .iter()
                .map(|(key, item)| (key.clone(), item.clone()))
                .collect();
            merged.extend(flat);
            Some(merged)
        }
        (Some(nested), None) => Some(
            nested
                .iter()
                .map(|(key, item)| (key.clone(), item.clone()))
                .collect(),
        ),
        (None, Some(flat)) => Some(flat),
        (None, None) => None,
    }
}

fn lookup<'a>(value: &'a Value, path: &[&str]) -> Option<&'a Value> {
    let mut cursor = value;
    for key in path {
        cursor = cursor.get(*key)?;
    }
    Some(cursor)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn high_confidence_only_drops_low_confidence_by_default() {
        let policy = SeverityPolicy::default();
        assert!(
            policy
                .resolve("dead-export", DiagnosticSeverity::INFORMATION, false)
                .is_none()
        );
        assert_eq!(
            policy.resolve("dead-export", DiagnosticSeverity::INFORMATION, true),
            Some(DiagnosticSeverity::INFORMATION)
        );
    }

    #[test]
    fn per_code_override_replaces_the_default() {
        let options = json!({
            "loctree": {
                "diagnostics": {
                    "highConfidenceOnly": false,
                    "severity": { "dead-export": "hint" }
                }
            }
        });
        let policy = policy_from_options(Some(&options));
        assert!(!policy.high_confidence_only);
        assert_eq!(
            policy.resolve("dead-export", DiagnosticSeverity::INFORMATION, true),
            Some(DiagnosticSeverity::HINT)
        );
    }
}
