//! Handler for `loct suppressions` — source-side silencer inventory surface.
//!
//! Wraps [`crate::analyzer::suppression_inventory`] (literal-only detection)
//! and renders one of three output shapes:
//!
//! 1. Default / `--summary` — count-per-kind table mirroring the visual
//!    style of `loct findings --summary` so operators get visual parity.
//! 2. `--json` — full structured array (one record per occurrence).
//! 3. Filtered human listing when `--type` is provided without `--summary`
//!    or `--json` (each match printed `file:line  kind  snippet`).
//!
//! # Tier boundary (read once, internalize forever)
//!
//! This handler is **free-tier scope**. It does NOT call semantic similarity
//! search, embedding-based suggestion, or LLM classification — and it MUST
//! NOT in any future revision. Adding "this suppression looks suspicious"
//! enrichment crosses into paid-tier Wave 7+ territory (see
//! `analyzer::suppression_inventory` module docs). Future agents touching
//! this file: keep the path literal-only or add an explicit
//! `feature = "semantic"` flag boundary.
//!
//! 𝚅𝚒𝚋𝚎𝚌𝚛𝚊𝚏𝚝𝚎𝚍. with AI Agents by Vetcoders (c)2024-2026 LibraxisAI

use std::collections::HashSet;
use std::path::PathBuf;

use super::super::super::command::SuppressionsOptions;
use super::super::{DispatchResult, GlobalOptions};
use crate::analyzer::suppression_inventory::{
    SilencerDiffReport, SilencerKind, SilencerMatch, check_fail_on_gate, diff_inventory_since,
    enrich_with_impact_and_gems, inventory_with_ignore, rank_prod_suppressions,
    resolve_ignore_globs,
};

/// Entry point dispatched from `Command::Suppressions`.
pub fn handle_suppressions_command(
    opts: &SuppressionsOptions,
    global: &GlobalOptions,
) -> DispatchResult {
    handle_suppressions_with_gate(opts, opts.since.as_deref(), &opts.fail_on, global)
}

/// Extended entry point supporting `--since <git-ref>` and `--fail-on <rule>`.
///
/// W2 Integrator wires `opts.since` / `opts.fail_on` into this entrypoint.
pub fn handle_suppressions_with_gate(
    opts: &SuppressionsOptions,
    since: Option<&str>,
    fail_on: &[String],
    global: &GlobalOptions,
) -> DispatchResult {
    let root = opts.root.clone().unwrap_or_else(|| PathBuf::from("."));

    if !root.exists() {
        eprintln!(
            "[loct][suppressions] root '{}' does not exist",
            root.display()
        );
        return DispatchResult::Exit(2);
    }

    // Parse --type filter tokens. Unknown tokens fail fast so the operator
    // doesn't get a silent empty report from a typo.
    let mut filter: HashSet<SilencerKind> = HashSet::new();
    for raw in &opts.kinds {
        for token in raw.split(',') {
            let token = token.trim();
            if token.is_empty() {
                continue;
            }
            match SilencerKind::from_filter(token) {
                Some(k) => {
                    filter.insert(k);
                }
                None => {
                    eprintln!(
                        "[loct][suppressions] unknown --type token '{}'. Valid: {}",
                        token,
                        valid_token_list()
                    );
                    return DispatchResult::Exit(2);
                }
            }
        }
    }

    // .semgrepignore filtering is ON by default (drop fixtures, vendored test
    // material, CLI-entry-points that engineers exclude from semgrep audits).
    // Operators opt back in with --include-fixtures.
    let extra_globs = resolve_ignore_globs(&root, !opts.include_fixtures);
    let want_json = opts.json || global.json;
    let snapshot = crate::snapshot::Snapshot::load_with_options(&root, false, true).ok();

    if let Some(base_ref) = since {
        let mut diff = match diff_inventory_since(
            &root,
            base_ref,
            &filter,
            &extra_globs,
            global.include_ignored,
        ) {
            Ok(d) => d,
            Err(err) => {
                eprintln!("[loct][suppressions][error] {err}");
                return DispatchResult::Exit(2);
            }
        };
        if let Some(ref snap) = snapshot {
            let mut tmp_inv = crate::analyzer::suppression_inventory::SilencerInventory {
                matches: std::mem::take(&mut diff.added_matches),
                counts: Default::default(),
                files_per_kind: Default::default(),
                total: 0,
                total_files: 0,
                excluded_by_ignore: 0,
                prod_count: diff.prod_added,
                test_count: diff.test_added,
                missing_reason_count: diff.missing_reason_added,
                prod_missing_reason_count: 0,
            };
            enrich_with_impact_and_gems(&root, &mut tmp_inv, Some(snap));
            diff.added_matches = tmp_inv.matches;
        }
        if want_json {
            match serde_json::to_string_pretty(&diff) {
                Ok(json) => println!("{json}"),
                Err(e) => {
                    eprintln!("[loct][suppressions][error] JSON serialization failed: {e}");
                    return DispatchResult::Exit(1);
                }
            }
        } else {
            print_diff_report(&diff);
        }
        if !fail_on.is_empty()
            && let Err(reason) = check_fail_on_gate(&diff.added_matches, fail_on)
        {
            eprintln!("[loct][suppressions][gate] {reason}");
            return DispatchResult::Exit(2);
        }
        return DispatchResult::Exit(0);
    }

    // Global `--include-ignored` opts `.loctignore` paths back in. Gitignore
    // still applies — same contract as the repo scanner.
    let mut inv = inventory_with_ignore(&root, &filter, &extra_globs, global.include_ignored);
    enrich_with_impact_and_gems(&root, &mut inv, snapshot.as_ref());

    let gate_matches = if !fail_on.is_empty() {
        inv.matches.clone()
    } else {
        Vec::new()
    };

    let has_scope_filter = opts.prod_only || opts.test_only || opts.missing_reason_only;
    if has_scope_filter {
        inv.matches.retain(|m| {
            let scope_ok = if opts.prod_only && !opts.test_only {
                !m.is_test
            } else if opts.test_only && !opts.prod_only {
                m.is_test
            } else {
                true
            };
            let reason_ok = !opts.missing_reason_only || m.missing_reason;
            scope_ok && reason_ok
        });
    }

    if want_json {
        match serde_json::to_string_pretty(&inv.matches) {
            Ok(json) => {
                println!("{}", json);
            }
            Err(e) => {
                eprintln!(
                    "[loct][suppressions][error] JSON serialization failed: {}",
                    e
                );
                return DispatchResult::Exit(1);
            }
        }
    } else if opts.summary || (filter.is_empty() && !has_scope_filter) {
        // Default to --summary when no other output mode is selected.
        print_summary(&inv, &root, !opts.include_fixtures);
    } else {
        print_list(&inv.matches);
    }

    if !fail_on.is_empty()
        && let Err(reason) = check_fail_on_gate(&gate_matches, fail_on)
    {
        eprintln!("[loct][suppressions][gate] {reason}");
        return DispatchResult::Exit(2);
    }
    DispatchResult::Exit(0)
}

fn valid_token_list() -> String {
    SilencerKind::all()
        .iter()
        .map(|k| k.label())
        .collect::<Vec<_>>()
        .join(", ")
}

fn print_summary(
    inv: &crate::analyzer::suppression_inventory::SilencerInventory,
    root: &std::path::Path,
    semgrepignore_applied: bool,
) {
    let suffix = if semgrepignore_applied {
        " (after .semgrepignore)"
    } else {
        " (including fixtures)"
    };
    println!("Suppression inventory — {}{}", root.display(), suffix);
    println!();

    if inv.matches.is_empty() {
        println!("  (no silencers detected)");
        return;
    }

    // Render in canonical order (matches the order in SilencerKind::all()).
    for kind in SilencerKind::all() {
        let label = kind.label();
        let Some(count) = inv.counts.get(label) else {
            continue;
        };
        let files = inv.files_per_kind.get(label).copied().unwrap_or(0);
        let note = annotation_for(*kind);
        let file_word = if files == 1 { "file" } else { "files" };
        if let Some(n) = note {
            println!(
                "  {:<22} : {:>4} ({} {}){}",
                label, count, files, file_word, n
            );
        } else {
            println!("  {:<22} : {:>4} ({} {})", label, count, files, file_word);
        }
    }

    println!();
    println!(
        "Total: {} silencers across {} files (prod: {}, test: {}, missing-reason: {}, prod missing-reason: {}).",
        inv.total,
        inv.total_files,
        inv.prod_count,
        inv.test_count,
        inv.missing_reason_count,
        inv.prod_missing_reason_count
    );
    println!(
        "Excluded: {} paths by .gitignore/.loctignore.",
        inv.excluded_by_ignore
    );

    let ranked_prod = rank_prod_suppressions(&inv.matches);
    let top_prod: Vec<_> = ranked_prod
        .into_iter()
        .filter(|m| m.blast_radius.is_some_and(|r| r > 0))
        .take(10)
        .collect();
    if !top_prod.is_empty() {
        println!("\nTop production suppressions by blast radius:");
        for m in top_prod {
            let reason_tag = if m.missing_reason {
                " [missing-reason]"
            } else {
                ""
            };
            println!(
                "  impact={:<3} {}:{}  {}{}",
                m.blast_radius.unwrap_or(0),
                m.file,
                m.line,
                m.kind.label(),
                reason_tag
            );
        }
    }

    let gems: Vec<_> = inv
        .matches
        .iter()
        .filter_map(|m| m.forgotten_gem.as_ref().map(|g| (m, g)))
        .take(10)
        .collect();
    if !gems.is_empty() {
        println!("\nDead-code forgotten gems (code_hits, test_hits, doc_hits):");
        for (m, gem) in gems {
            println!(
                "  {}:{}  {} -> ({}, {}, {})",
                m.file, m.line, gem.symbol, gem.code_hits, gem.test_hits, gem.doc_hits
            );
        }
    }

    println!(
        "Tip: `loct suppressions --type <kind>` to list one bucket; \
         `--json` for full machine output."
    );
}

fn annotation_for(kind: SilencerKind) -> Option<&'static str> {
    match kind {
        SilencerKind::DeadCode => Some("  <- forgotten gems"),
        SilencerKind::UnsafeEnvVar => Some("  (Rust 2024 boilerplate)"),
        _ => None,
    }
}

fn print_diff_report(diff: &SilencerDiffReport) {
    println!(
        "Suppression diff since {} — {} newly added/expanded (prod: {}, test: {}, missing-reason: {})",
        diff.since,
        diff.added_matches.len(),
        diff.prod_added,
        diff.test_added,
        diff.missing_reason_added
    );
    if !diff.added_matches.is_empty() {
        println!();
        print_list(&diff.added_matches);
    }
}

fn print_list(matches: &[SilencerMatch]) {
    if matches.is_empty() {
        println!("(no matches)");
        return;
    }
    for m in matches {
        let rule = m
            .rule_id
            .as_ref()
            .map(|r| format!("  [{}]", r))
            .unwrap_or_default();
        let scope = if m.is_test { "test" } else { "prod" };
        let reason_tag = if m.missing_reason {
            " [missing-reason]"
        } else {
            ""
        };
        let impact_tag = m
            .blast_radius
            .map(|r| format!(" [impact={r}]"))
            .unwrap_or_default();
        let gem_tag = m
            .forgotten_gem
            .as_ref()
            .map(|g| {
                format!(
                    " [gem {} hits=({},{},{})]",
                    g.symbol, g.code_hits, g.test_hits, g.doc_hits
                )
            })
            .unwrap_or_default();
        println!(
            "  {}:{}  [{}] {}{}{}{}{}  {}",
            m.file,
            m.line,
            scope,
            m.kind.label(),
            rule,
            reason_tag,
            impact_tag,
            gem_tag,
            m.snippet
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn write(root: &std::path::Path, rel: &str, content: &str) {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, content).unwrap();
    }

    #[test]
    fn handler_returns_exit_0_on_clean_repo() {
        let tmp = TempDir::new().unwrap();
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(tmp.path())
            .output()
            .ok();
        write(tmp.path(), "src/lib.rs", "fn x() {}\n");
        let opts = SuppressionsOptions {
            root: Some(tmp.path().to_path_buf()),
            summary: true,
            ..Default::default()
        };
        let global = GlobalOptions::default();
        match handle_suppressions_command(&opts, &global) {
            DispatchResult::Exit(0) => {}
            other => panic!("expected Exit(0), got {:?}", debug_dispatch(&other)),
        }
    }

    #[test]
    fn handler_rejects_unknown_type_filter() {
        let tmp = TempDir::new().unwrap();
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(tmp.path())
            .output()
            .ok();
        let opts = SuppressionsOptions {
            root: Some(tmp.path().to_path_buf()),
            kinds: vec!["bogus-kind".to_string()],
            ..Default::default()
        };
        let global = GlobalOptions::default();
        match handle_suppressions_command(&opts, &global) {
            DispatchResult::Exit(2) => {}
            other => panic!("expected Exit(2), got {:?}", debug_dispatch(&other)),
        }
    }

    fn debug_dispatch(r: &DispatchResult) -> String {
        match r {
            DispatchResult::Exit(c) => format!("Exit({})", c),
            DispatchResult::ShowHelp => "ShowHelp".to_string(),
            DispatchResult::ShowLegacyHelp => "ShowLegacyHelp".to_string(),
            DispatchResult::ShowFullHelp => "ShowFullHelp".to_string(),
            DispatchResult::ShowVersion => "ShowVersion".to_string(),
            DispatchResult::Continue(_) => "Continue".to_string(),
        }
    }
}
