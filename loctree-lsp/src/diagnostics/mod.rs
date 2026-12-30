//! Diagnostics generation for loctree LSP
//!
//! Converts loctree analysis results into LSP Diagnostic objects.
//!
//! 𝚅𝚒𝚋𝚎𝚌𝚛𝚊𝚏𝚝𝚎𝚍. with AI Agents by Vetcoders ⓒ 2025-2026 Vetcoders

mod cycles;
mod dead;
mod policy;
mod signals;
mod twins;

pub use cycles::cycle_diagnostics;
pub use dead::dead_export_diagnostics;
pub use policy::{SeverityPolicy, policy_from_options};
pub use twins::twin_diagnostics;

use tower_lsp::lsp_types::Diagnostic;

use crate::snapshot::SnapshotState;

/// Collect all diagnostics for a file.
pub async fn collect_diagnostics(
    snapshot: &SnapshotState,
    file_path: &str,
    policy: &SeverityPolicy,
) -> Vec<Diagnostic> {
    current_diagnostics(snapshot, file_path, policy)
        .await
        .unwrap_or_default()
}

pub(crate) async fn current_diagnostics(
    snapshot: &SnapshotState,
    file_path: &str,
    policy: &SeverityPolicy,
) -> Option<Vec<Diagnostic>> {
    if snapshot.needs_query() {
        return None;
    }
    let mut diagnostics = Vec::new();
    diagnostics.extend(dead_export_diagnostics(snapshot, file_path, policy).await);
    diagnostics.extend(cycle_diagnostics(snapshot, file_path, policy).await);
    diagnostics.extend(twin_diagnostics(snapshot, file_path, policy).await);
    if let Some(guard) = snapshot.get().await
        && let Some(loaded) = guard.as_ref()
    {
        diagnostics.extend(signals::signal_diagnostics(
            &loaded.snapshot,
            &loaded.workspace_root,
            file_path,
            policy,
        ));
    }
    (!snapshot.needs_query()).then_some(diagnostics)
}
