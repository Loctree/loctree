//! Public Context Atlas API for non-CLI library consumers.
//!
//! MCP servers, LSP integrations, and editor extensions materialize and consume
//! the navigable Context Atlas (precomputed cards on disk) through this module
//! without depending on CLI-internal layout.
//!
//! For the dense in-memory ContextPack tuned for token budgets, see
//! [`crate::pack`]. The two pipelines are complementary — agents pick the shape
//! that fits.

pub use crate::cli::command::ContextOptions;
pub use crate::cli::dispatch::render_context_pack_markdown as render_context_markdown;
pub use crate::cli::dispatch::{
    ContextAtlasManifest, ContextPack, atlas_dir_for_project, checked_atlas_dir,
    compose_context_pack, compose_context_pack_from_snapshot, materialize_context_atlas,
    render_context_pack_markdown,
};

/// Read a manifest from an admitted atlas directory. Incompatible manifests
/// are unavailable until a new atlas is materialized.
pub fn read_compatible_manifest(dir: &std::path::Path) -> std::io::Result<serde_json::Value> {
    let path = dir.join("manifest.json");
    let raw = crate::fs_utils::read_to_string_within(dir, &path)?;
    let manifest: serde_json::Value = serde_json::from_str(&raw)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    if !manifest_is_compatible(&manifest) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "Context Atlas cards need to be rebuilt. Run `loct context` to refresh.",
        ));
    }
    Ok(manifest)
}

pub fn manifest_is_compatible(manifest: &serde_json::Value) -> bool {
    manifest.get("analysis_generation").and_then(|v| v.as_str())
        == Some(crate::snapshot::ANALYSIS_GENERATION)
        && manifest
            .get("program_version")
            .and_then(|v| v.as_str())
            .is_some_and(|version| !version.trim().is_empty())
}
