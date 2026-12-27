//! High-confidence diagnostics that read public extraction carriers.
//!
//! Tauri gaps use `FileAnalysis` command fields and ignore
//! `unconfirmed_import`. Python LEGB uses `loctree::analyzer::py::legb_findings_in_workspace`.
//! UniFFI has no public "unmatched export" getter (`uniffi_liveness` is
//! crate-private), so a hover-tier hint is emitted only when the Rust
//! source shows `#[uniffi::export]` and `link_uniffi_exports` has no Swift
//! consumer for that symbol.

use std::collections::HashSet;
use std::path::Path;

use loctree::snapshot::Snapshot;
use loctree::types::FileAnalysis;
use tower_lsp::lsp_types::{Diagnostic, DiagnosticSeverity, NumberOrString, Position, Range};

use super::policy::SeverityPolicy;
use crate::diagnostic_codes::DiagnosticCode;

pub fn signal_diagnostics(
    snapshot: &Snapshot,
    workspace_root: &Path,
    file_path: &str,
    policy: &SeverityPolicy,
) -> Vec<Diagnostic> {
    let Some(file) = find_file(&snapshot.files, file_path) else {
        return Vec::new();
    };
    let mut diagnostics = Vec::new();
    diagnostics.extend(tauri_diagnostics(snapshot, file, policy));
    diagnostics.extend(legb_diagnostics(snapshot, workspace_root, file, policy));
    diagnostics.extend(uniffi_diagnostics(snapshot, workspace_root, file, policy));
    diagnostics
}

fn tauri_diagnostics(
    snapshot: &Snapshot,
    file: &FileAnalysis,
    policy: &SeverityPolicy,
) -> Vec<Diagnostic> {
    let handlers = handler_names(snapshot);
    let mut diagnostics = Vec::new();
    for call in &file.command_calls {
        if call.unconfirmed_import || call.plugin_name.is_some() {
            continue;
        }
        let name = call
            .exposed_name
            .clone()
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| call.name.clone());
        if name.is_empty() || handlers.contains(&name) {
            continue;
        }
        let Some(severity) = policy.resolve(
            DiagnosticCode::TauriBrokenHandler.as_str(),
            DiagnosticSeverity::WARNING,
            true,
        ) else {
            continue;
        };
        diagnostics.push(line_diagnostic(
            call.line,
            severity,
            DiagnosticCode::TauriBrokenHandler.as_str(),
            format!(
                "Tauri command '{name}' is invoked with a confirmed import and has no registered handler"
            ),
        ));
    }
    diagnostics
}

fn handler_names(snapshot: &Snapshot) -> HashSet<String> {
    let mut names = HashSet::new();
    for file in &snapshot.files {
        for handler in &file.command_handlers {
            if !handler.name.is_empty() {
                names.insert(handler.name.clone());
            }
            if let Some(exposed) = &handler.exposed_name
                && !exposed.is_empty()
            {
                names.insert(exposed.clone());
            }
        }
        for registered in &file.tauri_registered_handlers {
            if !registered.is_empty() {
                names.insert(registered.clone());
            }
        }
    }
    names
}

fn legb_diagnostics(
    snapshot: &Snapshot,
    workspace_root: &Path,
    file: &FileAnalysis,
    policy: &SeverityPolicy,
) -> Vec<Diagnostic> {
    if !file.path.ends_with(".py") {
        return Vec::new();
    }
    let Some(source) = read_source(workspace_root, &file.path) else {
        return Vec::new();
    };
    if !source.contains("import") {
        return Vec::new();
    }
    let _ = snapshot;
    loctree::analyzer::py::legb_findings_in_workspace(
        &source,
        Path::new(&file.path),
        workspace_root,
    )
    .into_iter()
    .filter_map(|finding| {
        let severity = policy.resolve(
            DiagnosticCode::LegbShadowedImport.as_str(),
            DiagnosticSeverity::INFORMATION,
            true,
        )?;
        Some(line_diagnostic(
            finding.line,
            severity,
            DiagnosticCode::LegbShadowedImport.as_str(),
            format!(
                "Python import '{}' is shadowed ({})",
                finding.name, finding.reason
            ),
        ))
    })
    .collect()
}

fn uniffi_diagnostics(
    snapshot: &Snapshot,
    workspace_root: &Path,
    file: &FileAnalysis,
    policy: &SeverityPolicy,
) -> Vec<Diagnostic> {
    if !file.path.ends_with(".rs") {
        return Vec::new();
    }
    let Some(source) = read_source(workspace_root, &file.path) else {
        return Vec::new();
    };
    if !source.contains("uniffi::export") {
        return Vec::new();
    }
    let links = loctree::analyzer::swift::link_uniffi_exports(&snapshot.files, &|path| {
        read_source(workspace_root, path)
    });
    let linked: HashSet<String> = links
        .into_iter()
        .filter(|link| paths_match(&link.rust_file, &file.path))
        .map(|link| link.rust_symbol)
        .collect();
    exported_uniffi_symbols(&source)
        .into_iter()
        .filter(|(symbol, _line)| !linked.contains(symbol))
        .filter_map(|(symbol, line)| {
            let severity = policy.resolve(
                DiagnosticCode::UniffiNoSwiftConsumer.as_str(),
                DiagnosticSeverity::HINT,
                true,
            )?;
            Some(line_diagnostic(
                line,
                severity,
                DiagnosticCode::UniffiNoSwiftConsumer.as_str(),
                format!(
                    "UniFFI export '{symbol}' has no observed Swift consumer (hover tier; unmatched-export liveness is not a public carrier)"
                ),
            ))
        })
        .collect()
}

/// `(symbol, 1-based line)` for a `#[uniffi::export]` immediately above a fn.
fn exported_uniffi_symbols(source: &str) -> Vec<(String, usize)> {
    let lines: Vec<&str> = source.lines().collect();
    let mut found = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if !line.contains("uniffi::export") {
            continue;
        }
        let Some(name_line) = lines.iter().skip(index + 1).find(|candidate| {
            let trimmed = candidate.trim();
            !trimmed.is_empty() && !trimmed.starts_with('#') && !trimmed.starts_with("//")
        }) else {
            continue;
        };
        if let Some(name) = fn_name(name_line) {
            let line = lines
                .iter()
                .position(|candidate| std::ptr::eq(*candidate, *name_line))
                .map_or(index + 2, |at| at + 1);
            found.push((name, line));
        }
    }
    found
}

fn fn_name(line: &str) -> Option<String> {
    let trimmed = line.trim();
    let rest = trimmed
        .strip_prefix("pub")
        .map(str::trim_start)
        .unwrap_or(trimmed);
    let rest = rest
        .strip_prefix("async")
        .map(str::trim_start)
        .unwrap_or(rest);
    let rest = rest.strip_prefix("fn")?.trim_start();
    let name: String = rest
        .chars()
        .take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '_')
        .collect();
    if name.is_empty() { None } else { Some(name) }
}

fn find_file<'a>(files: &'a [FileAnalysis], file_path: &str) -> Option<&'a FileAnalysis> {
    let normalized = file_path.trim_start_matches('/');
    files.iter().find(|file| {
        file.path == file_path
            || file.path.trim_start_matches('/') == normalized
            || file.path.ends_with(file_path)
            || file_path.ends_with(&file.path)
    })
}

fn paths_match(left: &str, right: &str) -> bool {
    let left = left.trim_start_matches("./").trim_start_matches('/');
    let right = right.trim_start_matches("./").trim_start_matches('/');
    left == right || left.ends_with(right) || right.ends_with(left)
}

fn read_source(workspace_root: &Path, rel: &str) -> Option<String> {
    let path = Path::new(rel);
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        workspace_root.join(path)
    };
    loctree::fs_utils::read_source_file(absolute).ok()
}

fn line_diagnostic(
    line_1_based: usize,
    severity: DiagnosticSeverity,
    code: &str,
    message: String,
) -> Diagnostic {
    let line = line_1_based.saturating_sub(1) as u32;
    Diagnostic {
        range: Range {
            start: Position { line, character: 0 },
            end: Position {
                line,
                character: 120,
            },
        },
        severity: Some(severity),
        code: Some(NumberOrString::String(code.to_string())),
        code_description: None,
        source: Some("loctree".to_string()),
        message,
        related_information: None,
        tags: None,
        data: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uniffi_attribute_names_the_following_function() {
        let source = "#[uniffi::export]\npub fn greet(name: String) -> String { name }\n";
        assert_eq!(
            exported_uniffi_symbols(source),
            vec![("greet".to_string(), 2)]
        );
    }

    #[test]
    fn confirmed_tauri_call_without_a_handler_is_reported() {
        let mut caller = FileAnalysis {
            path: "src/app.ts".into(),
            ..FileAnalysis::default()
        };
        caller.command_calls.push(loctree::types::CommandRef {
            name: "missing_cmd".into(),
            exposed_name: None,
            line: 8,
            generic_type: None,
            payload: None,
            plugin_name: None,
            unconfirmed_import: false,
        });
        caller.command_calls.push(loctree::types::CommandRef {
            name: "guessed".into(),
            exposed_name: None,
            line: 9,
            generic_type: None,
            payload: None,
            plugin_name: None,
            unconfirmed_import: true,
        });
        let mut snapshot = Snapshot::new(vec![".".into()]);
        snapshot.files = vec![caller];
        let diagnostics =
            tauri_diagnostics(&snapshot, &snapshot.files[0], &SeverityPolicy::default());
        assert_eq!(diagnostics.len(), 1);
        assert!(diagnostics[0].message.contains("missing_cmd"));
    }
}
