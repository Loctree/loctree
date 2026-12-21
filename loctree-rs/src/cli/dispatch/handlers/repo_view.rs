//! CLI handler for `loct repo-view`.
//!
//! Uses the DB-first snapshot freshness authority (`load_or_create_snapshot`)
//! and renders the canonical compact [`crate::repo_view::RepoView`] shared
//! with MCP `repo-view`, instead of routing through legacy `Mode::ForAi` with
//! `force_full_scan = true`.

use std::path::PathBuf;

use crate::cli::command::{GlobalOptions, RepoViewOptions};
use crate::repo_view::build_repo_view;

use super::super::DispatchResult;

/// Execute `loct repo-view [PROJECT]`.
pub fn handle_repo_view_command(opts: &RepoViewOptions, global: &GlobalOptions) -> DispatchResult {
    let requested = opts.project.clone().unwrap_or_else(|| PathBuf::from("."));
    if !requested.is_dir() {
        eprintln!(
            "[loct][error] Root \"{}\" is not a directory",
            requested.display()
        );
        return DispatchResult::Exit(1);
    }

    let root = requested.canonicalize().unwrap_or(requested);
    let mut snapshot_global = global.clone();
    // `loct repo-view` always emits compact JSON to stdout.
    snapshot_global.json = true;

    let snapshot = match super::super::load_or_create_snapshot(&root, &snapshot_global) {
        Ok(snapshot) => snapshot,
        Err(err) => {
            eprintln!("[loct][error] {err}");
            return DispatchResult::Exit(1);
        }
    };

    let overview = build_repo_view(&snapshot, &root);
    match serde_json::to_string_pretty(&overview) {
        Ok(json) => {
            println!("{json}");
            DispatchResult::Exit(0)
        }
        Err(err) => {
            eprintln!("[loct][error] failed to serialize repo-view: {err}");
            DispatchResult::Exit(1)
        }
    }
}
