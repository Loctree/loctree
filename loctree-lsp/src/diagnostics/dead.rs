//! Dead export diagnostics
//!
//! Converts dead export findings to LSP diagnostics.
//!
//! 𝚅𝚒𝚋𝚎𝚌𝚛𝚊𝚏𝚝𝚎𝚍. with AI Agents by Vetcoders ⓒ 2025-2026 Vetcoders

use tower_lsp::lsp_types::{Diagnostic, DiagnosticSeverity, NumberOrString, Position, Range};

use super::policy::SeverityPolicy;
use crate::diagnostic_codes::DiagnosticCode;
use crate::snapshot::SnapshotState;

/// Generate diagnostics for dead exports in a file.
///
/// Only high and very-high confidence rows are published by default.
/// Their severity is Information unless a per-code override says otherwise.
pub async fn dead_export_diagnostics(
    snapshot: &SnapshotState,
    file_path: &str,
    policy: &SeverityPolicy,
) -> Vec<Diagnostic> {
    let dead_exports = snapshot.dead_exports_for_file(file_path).await;

    dead_exports
        .into_iter()
        .filter_map(|dead| {
            let high = matches!(dead.confidence.as_str(), "high" | "very-high");
            let severity = policy.resolve(
                DiagnosticCode::DeadExport.as_str(),
                DiagnosticSeverity::INFORMATION,
                high,
            )?;

            // Line numbers in LSP are 0-indexed
            let line = dead.line.saturating_sub(1) as u32;

            Some(Diagnostic {
                range: Range {
                    start: Position { line, character: 0 },
                    end: Position {
                        line,
                        character: 100,
                    },
                },
                severity: Some(severity),
                code: Some(NumberOrString::String(
                    DiagnosticCode::DeadExport.as_str().to_string(),
                )),
                code_description: None,
                source: Some("loctree".to_string()),
                message: format!(
                    "Dead export '{}' [{} confidence]: {}",
                    dead.symbol, dead.confidence, dead.reason
                ),
                related_information: None,
                tags: None,
                data: None,
            })
        })
        .collect()
}
