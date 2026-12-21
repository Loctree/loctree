//! Analysis-related command handlers
//!
//! Handles: dead, cycles, commands, events, pipelines, insights, manifests, routes, zombie

use super::super::super::command::{
    AuditOptions, CommandsOptions, CyclesOptions, DeadOptions, DoctorOptions, EventsOptions,
    FocusOptions, FollowOptions, HealthOptions, HotspotsOptions, InsightsOptions, LayoutmapOptions,
    ManifestsOptions, PipelinesOptions, PlanOptions, RoutesOptions, TraceOptions, ZombieOptions,
};
use super::super::{
    DispatchResult, GlobalOptions, load_or_create_snapshot, load_or_create_snapshot_for_roots,
    with_command_snapshot_cache,
};
use super::deprecation::warn_deprecated;
use crate::analysis_reports::is_test_file_path;
use crate::output_budget::more_tail;
use crate::progress::Spinner;

/// Handle the follow command - unified wrapper over the existing analysis scopes.
pub fn handle_follow_command(opts: &FollowOptions, global: &GlobalOptions) -> DispatchResult {
    use std::path::PathBuf;

    // File paths are scope filters under the enclosing git (or parent) root —
    // never scan roots. Passing a file used to force a refresh with
    // "Not a directory (os error 20)" (private contributor feedback 2026-08-11).
    let default_root = [PathBuf::from(".")];
    let requested = if opts.roots.is_empty() {
        default_root.as_slice()
    } else {
        opts.roots.as_slice()
    };
    let roots = normalize_follow_scan_roots(requested);
    let first_root = roots.first().cloned().unwrap_or_else(|| PathBuf::from("."));

    match opts.scope.as_str() {
        "dead" => handle_dead_command(
            &DeadOptions {
                roots,
                top: opts.limit,
                workspace_closed: opts.workspace_closed,
                ..Default::default()
            },
            global,
        ),
        "cycles" => handle_cycles_command(
            &CyclesOptions {
                roots,
                limit: opts.limit,
                ..Default::default()
            },
            global,
        ),
        "twins" => handle_twins_follow(&roots, opts.limit, opts.class.clone(), opts.offset, global),
        "hotspots" => handle_hotspots_command(
            &HotspotsOptions {
                root: Some(first_root),
                limit: opts.limit,
                ..Default::default()
            },
            global,
        ),
        "trace" => {
            let Some(handler) = opts.handler.clone() else {
                eprintln!("[loct][error] follow trace requires --handler <name>");
                return DispatchResult::Exit(1);
            };
            handle_trace_command(&TraceOptions { handler, roots }, global)
        }
        "commands" => handle_commands_command(
            &CommandsOptions {
                roots,
                limit: opts.limit,
                ..Default::default()
            },
            global,
        ),
        "events" => handle_events_command(
            &EventsOptions {
                roots,
                limit: opts.limit,
                ..Default::default()
            },
            global,
        ),
        "pipelines" => handle_pipelines_command(&PipelinesOptions { roots }, global),
        "all" => with_command_snapshot_cache(|| {
            handle_follow_all(&roots, opts.limit.unwrap_or(3), global)
        }),
        other => {
            eprintln!(
                "[loct][error] unknown follow scope '{}'. Valid: all, dead, cycles, twins, hotspots, trace, commands, events, pipelines",
                other
            );
            DispatchResult::Exit(1)
        }
    }
}

/// Convert follow PATH args into snapshot scan roots.
///
/// A file path keeps the repository (git root or parent dir) as the scan root
/// so `loct follow path/to/file.rs` does not treat the file as a new project
/// root and crash with "Not a directory".
fn normalize_follow_scan_roots(roots: &[std::path::PathBuf]) -> Vec<std::path::PathBuf> {
    use std::path::{Path, PathBuf};

    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut out: Vec<PathBuf> = Vec::new();
    for raw in roots {
        let path = if raw.is_absolute() {
            raw.clone()
        } else {
            cwd.join(raw)
        };
        let resolved = if path.is_file() {
            let parent = path.parent().unwrap_or(Path::new("."));
            crate::git::find_git_root(parent).unwrap_or_else(|| parent.to_path_buf())
        } else if path.is_dir() {
            path
        } else {
            // Non-existent path: keep as-is (downstream may error more clearly).
            raw.clone()
        };
        let canon = resolved.canonicalize().unwrap_or(resolved);
        if !out.iter().any(|existing| existing == &canon) {
            out.push(canon);
        }
    }
    if out.is_empty() {
        out.push(cwd);
    }
    out
}

#[cfg(test)]
mod follow_root_tests {
    use super::normalize_follow_scan_roots;
    use std::fs;
    use std::path::PathBuf;
    use tempfile::TempDir;

    #[test]
    fn follow_file_path_resolves_to_enclosing_git_root() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        // Minimal git repo so find_git_root works.
        std::process::Command::new("git")
            .args(["init"])
            .current_dir(root)
            .output()
            .expect("git init");
        let src = root.join("src");
        fs::create_dir_all(&src).unwrap();
        let file = src.join("lib.rs");
        fs::write(&file, "fn main() {}").unwrap();

        let roots = normalize_follow_scan_roots(std::slice::from_ref(&file));
        assert_eq!(roots.len(), 1);
        let expected = root.canonicalize().unwrap();
        assert_eq!(roots[0], expected);
    }

    #[test]
    fn follow_dir_path_stays_directory() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let roots = normalize_follow_scan_roots(std::slice::from_ref(&root));
        assert_eq!(roots, vec![root]);
    }

    #[test]
    fn follow_dot_default_is_cwd_like() {
        let roots = normalize_follow_scan_roots(&[PathBuf::from(".")]);
        assert_eq!(roots.len(), 1);
        assert!(roots[0].is_dir());
    }
}

fn handle_twins_follow(
    roots: &[std::path::PathBuf],
    limit: Option<usize>,
    class: Option<String>,
    offset: usize,
    global: &GlobalOptions,
) -> DispatchResult {
    let path = roots.first().cloned();
    super::ai::handle_twins_command(
        &super::super::super::command::TwinsOptions {
            path,
            limit,
            class,
            offset,
            omit_dead_parrots: true,
            ..Default::default()
        },
        global,
    )
}

/// Build the aggregated `follow all --json` report: ONE JSON object carrying
/// machine-readable counts across the dead / cycles / twins / hotspots scopes,
/// plus the top `limit` items for the list-shaped scopes. Per-scope full detail
/// stays in `loct follow <scope> --json`. Dead count uses the canonical dead
/// pipeline (`compute_dead_truth`), so it agrees with repo-view / health /
/// twins — the count never forks.
fn build_follow_all_report(
    snapshot: &crate::snapshot::Snapshot,
    limit: usize,
) -> serde_json::Value {
    use crate::analyzer::cycles::find_cycles_classified_with_lazy;
    use crate::analyzer::dead_parrots::compute_dead_truth;
    use crate::analyzer::twins::find_dead_parrots;
    use std::collections::HashMap;

    // Dead exports (canonical pipeline — same number as repo-view/health/twins).
    let dead = compute_dead_truth(snapshot).dead;
    let mut remaining = limit;
    let dead_top: Vec<_> = dead.iter().take(remaining).collect();
    remaining = remaining.saturating_sub(dead_top.len());

    // Import cycles.
    let edges: Vec<(String, String, String)> = snapshot
        .edges
        .iter()
        .map(|e| (e.from.clone(), e.to.clone(), e.label.clone()))
        .collect();
    let (mut cycles, _lazy) = find_cycles_classified_with_lazy(&edges);
    let view = crate::suppressions::ReviewedView::for_snapshot(snapshot);
    cycles.retain(|cycle| !view.cycle_suppressed(&cycle.nodes));
    let cycle_top: Vec<_> = cycles.iter().take(remaining).collect();
    remaining = remaining.saturating_sub(cycle_top.len());

    // Structural twin signals.
    let exact_twins = view.twins(
        &snapshot.files,
        false,
        None,
        &mut crate::analyzer::twins::TwinSources::for_snapshot(snapshot),
    );
    let mut dead_parrots = find_dead_parrots(&snapshot.files, false, false).dead_parrots;
    view.parrots(&mut dead_parrots);

    // Import hotspots (in/out degree), mirroring `handle_hotspots_command`.
    let mut in_degree: HashMap<&str, usize> = HashMap::new();
    let mut out_degree: HashMap<&str, usize> = HashMap::new();
    for file in &snapshot.files {
        in_degree.entry(file.path.as_str()).or_insert(0);
        out_degree.entry(file.path.as_str()).or_insert(0);
    }
    for edge in &snapshot.edges {
        *in_degree.entry(edge.to.as_str()).or_insert(0) += 1;
        *out_degree.entry(edge.from.as_str()).or_insert(0) += 1;
    }
    let mut hotspots: Vec<(&str, usize, usize)> = in_degree
        .iter()
        .map(|(path, &in_deg)| (*path, in_deg, out_degree.get(path).copied().unwrap_or(0)))
        .filter(|(_, in_deg, _)| *in_deg > 0)
        .collect();
    hotspots.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    let hotspot_count = hotspots.len();
    let hotspot_top: Vec<serde_json::Value> = hotspots
        .iter()
        .take(remaining)
        .map(|(path, in_deg, out_deg)| {
            let category = match *in_deg {
                n if n >= 10 => "CORE",
                n if n >= 3 => "SHARED",
                _ => "PERIPHERAL",
            };
            serde_json::json!({
                "path": path,
                "in_degree": in_deg,
                "out_degree": out_deg,
                "category": category,
            })
        })
        .collect();

    let returned = dead_top.len() + cycle_top.len() + hotspot_top.len();
    let total = dead.len() + cycles.len() + hotspot_count;

    serde_json::json!({
        "scope": "all",
        "page": {
            "semantics": "global",
            "limit": limit,
            "returned": returned,
            "total": total,
            "has_more": returned < total,
        },
        "note": "One global result budget is shared by dead, cycles, and hotspots. Counts and twins summaries remain complete; use the scoped commands for detail.",
        "dead": { "count": dead.len(), "top": dead_top },
        "cycles": { "count": cycles.len(), "cycles": cycle_top },
        "twins": { "exact_twins": exact_twins.len(), "dead_parrots": dead_parrots.len() },
        "hotspots": { "count": hotspot_count, "top": hotspot_top },
    })
}

fn handle_follow_all(
    roots: &[std::path::PathBuf],
    limit: usize,
    global: &GlobalOptions,
) -> DispatchResult {
    // `all` is an aggregate surface, so invoking each full renderer would turn
    // `--limit N` into roughly four independent N-sized payloads. Build one
    // bounded summary for both JSON and human output instead.
    let snapshot = match load_or_create_snapshot_for_roots(roots, global) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[loct][error] {}", e);
            return DispatchResult::Exit(1);
        }
    };
    let report = build_follow_all_report(&snapshot, limit);
    if global.json {
        match serde_json::to_string_pretty(&report) {
            Ok(json) => println!("{}", json),
            Err(e) => {
                eprintln!("[loct][error] Failed to serialize follow report: {}", e);
                return DispatchResult::Exit(1);
            }
        }
        return DispatchResult::Exit(0);
    }

    let page = &report["page"];
    println!("Follow summary (global limit {}):", limit);
    println!(
        "  dead: {} | cycles: {} | twins: {} exact / {} dead | hotspots: {}",
        report["dead"]["count"],
        report["cycles"]["count"],
        report["twins"]["exact_twins"],
        report["twins"]["dead_parrots"],
        report["hotspots"]["count"],
    );
    println!(
        "  emitted {} of {} bounded findings{}",
        page["returned"],
        page["total"],
        if page["has_more"].as_bool().unwrap_or(false) {
            "; more available via scoped follow commands"
        } else {
            ""
        }
    );

    DispatchResult::Exit(0)
}

/// Filter dead export candidates by path regex or substring.
pub(crate) fn filter_dead_by_path(
    dead_exports: &mut Vec<crate::analyzer::dead_parrots::DeadExport>,
    path_filter: Option<&str>,
    with_shadows: bool,
) -> Result<(), String> {
    let Some(filter) = path_filter else {
        return Ok(());
    };

    if with_shadows {
        return Err("--path filter is not supported with --with-shadows".to_string());
    }

    let clean_filter = if let Some(stripped) = filter.strip_prefix("./") {
        stripped
    } else {
        filter
    };

    let re = regex::Regex::new(clean_filter)
        .map_err(|e| format!("invalid --path regex '{}': {}", filter, e))?;

    dead_exports.retain(|candidate| {
        let norm_file = candidate.file.replace('\\', "/");
        let norm_file = norm_file.trim_start_matches("./");
        clean_filter.is_empty() || clean_filter == "." || re.is_match(norm_file)
    });

    Ok(())
}

/// Handle the dead command - detect dead exports
pub fn handle_dead_command(opts: &DeadOptions, global: &GlobalOptions) -> DispatchResult {
    use crate::analyzer::dead_parrots::{
        DeadFilterConfig, compute_dead_truth_with, print_dead_exports,
    };
    use std::path::Path;
    use std::path::PathBuf;

    // Show spinner unless in quiet/json mode
    let spinner = if !global.quiet && !global.json {
        Some(Spinner::new("Analyzing dead exports..."))
    } else {
        None
    };

    // Load snapshot (auto-scan if missing) using ALL provided roots.
    let roots: Vec<PathBuf> = if opts.roots.is_empty() {
        vec![PathBuf::from(".")]
    } else {
        opts.roots.clone()
    };
    let root = roots.first().map(|p| p.as_path()).unwrap_or(Path::new("."));

    let snapshot = match load_or_create_snapshot_for_roots(&roots, global) {
        Ok(s) => s,
        Err(e) => {
            if let Some(s) = spinner {
                s.finish_error(&format!("Failed to load snapshot: {}", e));
            } else {
                eprintln!("[loct][error] {}", e);
            }
            return DispatchResult::Exit(1);
        }
    };

    // Determine confidence level
    let high_confidence = opts.confidence.as_deref() == Some("high");
    let dead_ok_globs = crate::fs_utils::load_loctignore_dead_ok_globs(root);

    // Canonical dead pipeline: same source as `loct twins`, `loct findings`
    // and repo-view — semantic suppression + literal/symbol-graph cross-check
    // + entry-point fence run on every surface, so the count never forks.
    let dead_truth = compute_dead_truth_with(
        &snapshot,
        DeadFilterConfig {
            include_tests: opts.with_tests,
            include_helpers: opts.with_helpers,
            library_mode: global.library_mode,
            example_globs: Vec::new(),
            python_library_mode: global.python_library,
            include_ambient: opts.with_ambient,
            include_dynamic: opts.with_dynamic,
            dead_ok_globs,
            workspace_closed: opts.workspace_closed,
        },
        high_confidence,
    );
    let mut dead_exports = dead_truth.dead;

    if let Err(err) = filter_dead_by_path(
        &mut dead_exports,
        opts.path_filter.as_deref(),
        opts.with_shadows,
    ) {
        if let Some(s) = spinner {
            s.finish_error(&err);
        } else {
            eprintln!("[loct][error] {}", err);
        }
        return DispatchResult::Exit(1);
    }

    if let Some(s) = spinner {
        if let Some(filter) = &opts.path_filter {
            s.finish_success(&format!(
                "Found {} dead export(s) in {}",
                dead_exports.len(),
                filter
            ));
        } else {
            s.finish_success(&format!("Found {} dead export(s)", dead_exports.len()));
        }
    }

    // Output results
    let output_mode = if global.json {
        crate::types::OutputMode::Json
    } else {
        crate::types::OutputMode::Human
    };

    if !global.json
        && let Some(filter) = &opts.path_filter
    {
        println!(
            "Coverage: path filter '{}' ({} matching)",
            filter,
            dead_exports.len()
        );
    }

    print_dead_exports(
        &dead_exports,
        output_mode,
        high_confidence,
        if opts.full {
            dead_exports.len()
        } else {
            opts.top.unwrap_or(20)
        },
    );

    DispatchResult::Exit(0)
}

/// Handle the pipelines command - pipeline summary (events/commands/risks/sealed)
pub fn handle_pipelines_command(opts: &PipelinesOptions, global: &GlobalOptions) -> DispatchResult {
    use crate::analyzer::pipelines::{
        CommandMaps, build_pipeline_summary_with_roots, load_configured_peer_roots,
    };
    use crate::analyzer::root_scan::scan_results_from_snapshot;
    use std::fmt::Write as _;
    use std::path::PathBuf;

    let spinner = if !global.quiet && !global.json {
        Some(Spinner::new("Building pipeline summary..."))
    } else {
        None
    };

    let mut roots: Vec<PathBuf> = if opts.roots.is_empty() {
        vec![PathBuf::from(".")]
    } else {
        opts.roots.clone()
    };
    let primary_root = roots.first().cloned().unwrap_or_else(|| PathBuf::from("."));
    for peer in load_configured_peer_roots(&primary_root) {
        if !roots.iter().any(|r| r == &peer) {
            roots.push(peer);
        }
    }

    let snapshot = if roots.len() > 1 {
        load_or_create_snapshot_for_roots(&roots, global)
    } else {
        load_or_create_snapshot(&primary_root, global)
    };
    let snapshot = match snapshot {
        Ok(s) => s,
        Err(e) => {
            if let Some(s) = spinner {
                s.finish_error(&format!("Failed to load snapshot: {}", e));
            } else {
                eprintln!("[loct][error] {}", e);
            }
            return DispatchResult::Exit(1);
        }
    };

    let summary_roots: Vec<PathBuf> = if snapshot.metadata.roots.is_empty() {
        roots.clone()
    } else {
        snapshot.metadata.roots.iter().map(PathBuf::from).collect()
    };
    let scan_results = scan_results_from_snapshot(&snapshot);
    let focus = None;
    let exclude = None;
    let pipeline_summary = build_pipeline_summary_with_roots(
        &scan_results.global_analyses,
        &summary_roots,
        &focus,
        &exclude,
        CommandMaps {
            fe_commands: &scan_results.global_fe_commands,
            be_commands: &scan_results.global_be_commands,
            fe_payloads: &scan_results.global_fe_payloads,
            be_payloads: &scan_results.global_be_payloads,
        },
    );

    if let Some(s) = spinner {
        s.finish_success("Pipeline summary ready");
    }

    if global.json {
        match serde_json::to_string_pretty(&pipeline_summary) {
            Ok(json) => println!("{}", json),
            Err(e) => {
                eprintln!("[loct][error] Failed to serialize pipeline summary: {}", e);
                return DispatchResult::Exit(1);
            }
        }
    } else {
        let mut text = String::new();
        let events = &pipeline_summary["events"];
        let stats = &events["stats"];
        let ghost = stats["ghostCount"].as_u64().unwrap_or(0);
        let orphan = stats["orphanCount"].as_u64().unwrap_or(0);
        let matched = stats["matched"].as_u64().unwrap_or(0);
        let emitted = stats["distinctEmitted"].as_u64().unwrap_or(0);
        let listened = stats["distinctListened"].as_u64().unwrap_or(0);

        let cmd_stats = &pipeline_summary["commands"]["stats"];
        let total_cmds = cmd_stats["total"].as_u64().unwrap_or(0);
        let calls = cmd_stats["withCalls"].as_u64().unwrap_or(0);
        let handlers = cmd_stats["withHandlers"].as_u64().unwrap_or(0);

        let risks = pipeline_summary["risks"]
            .as_array()
            .map(|v| v.len())
            .unwrap_or(0);

        let channel_stats = &pipeline_summary["channels"]["stats"];
        let channels = channel_stats["channels"].as_u64().unwrap_or(0);
        let channels_unresolved = channel_stats["unresolved"].as_u64().unwrap_or(0);

        let verdicts = &pipeline_summary["verdictSummary"];
        let v_closed = verdicts["closed"].as_u64().unwrap_or(0);
        let v_open = verdicts["open"].as_u64().unwrap_or(0);
        let v_ext = verdicts["externalBoundary"].as_u64().unwrap_or(0);
        let v_dyn = verdicts["dynamic"].as_u64().unwrap_or(0);

        let _ = writeln!(text, "Pipeline Summary:");
        let _ = writeln!(
            text,
            "  Verdicts: {} CLOSED, {} OPEN, {} EXTERNAL_BOUNDARY, {} DYNAMIC",
            v_closed, v_open, v_ext, v_dyn
        );
        let _ = writeln!(
            text,
            "  Events: {} emitted, {} listened, {} matched",
            emitted, listened, matched
        );
        let _ = writeln!(text, "  Ghost emits: {}", ghost);
        let _ = writeln!(text, "  Orphan listeners: {}", orphan);
        let _ = writeln!(
            text,
            "  Commands: {} total ({} FE calls, {} handlers)",
            total_cmds, calls, handlers
        );
        if channels > 0 || channels_unresolved > 0 {
            let _ = writeln!(
                text,
                "  Rust channels: {} ({} with both sides observed, {} send-only, {} recv-only, {} created-only, {} unresolved endpoints; lexical observations, runtime unproven) — `loct pipelines --json` → channels",
                channels,
                channel_stats["observedBoth"].as_u64().unwrap_or(0),
                channel_stats["sendOnly"].as_u64().unwrap_or(0),
                channel_stats["recvOnly"].as_u64().unwrap_or(0),
                channel_stats["createdOnly"].as_u64().unwrap_or(0),
                channels_unresolved
            );
        }
        let _ = writeln!(text, "  Risks: {}", risks);

        if let Some(sealed) = pipeline_summary["sealedPipelines"].as_array() {
            let open_items: Vec<&serde_json::Value> = sealed
                .iter()
                .filter(|p| p["verdict"].as_str() == Some("OPEN"))
                .collect();
            if !open_items.is_empty() {
                let _ = writeln!(text, "\nOpen Pipelines ({}):", open_items.len());
                for p in open_items.iter().take(25) {
                    let name = p["name"].as_str().unwrap_or("(unknown)");
                    if let Some(bh) = p.get("broken_hop").and_then(|v| v.as_object()) {
                        let file = bh.get("file").and_then(|v| v.as_str()).unwrap_or("?");
                        let line = bh.get("line").and_then(|v| v.as_u64()).unwrap_or(0);
                        let reason = bh.get("reason").and_then(|v| v.as_str()).unwrap_or("open");
                        let detail = bh.get("detail").and_then(|v| v.as_str()).unwrap_or("");
                        let _ = writeln!(
                            text,
                            "  [OPEN] {} -> {}:{} ({}: {})",
                            name, file, line, reason, detail
                        );
                    } else {
                        let _ = writeln!(text, "  [OPEN] {}", name);
                    }
                }
                if let Some(tail) = more_tail(
                    open_items.len().saturating_sub(25),
                    "open pipelines",
                    "pass --json",
                ) {
                    let _ = writeln!(text, "  {tail}");
                }
            }

            let boundary_items: Vec<&serde_json::Value> = sealed
                .iter()
                .filter(|p| p["verdict"].as_str() == Some("EXTERNAL_BOUNDARY"))
                .collect();
            if !boundary_items.is_empty() {
                let _ = writeln!(text, "\nExternal Boundaries ({}):", boundary_items.len());
                for p in boundary_items.iter().take(15) {
                    let name = p["name"].as_str().unwrap_or("(unknown)");
                    let detail = p["external_service"]
                        .as_str()
                        .or_else(|| p["broken_hop"]["detail"].as_str())
                        .unwrap_or("declared service");
                    let _ = writeln!(text, "  [EXTERNAL_BOUNDARY] {} — {}", name, detail);
                }
                if let Some(tail) = more_tail(
                    boundary_items.len().saturating_sub(15),
                    "external boundaries",
                    "pass --json",
                ) {
                    let _ = writeln!(text, "  {tail}");
                }
            }
        }

        if let Some(convs) = pipeline_summary["convergences"].as_array()
            && !convs.is_empty()
        {
            let _ = writeln!(text, "\nConvergent Targets ({}):", convs.len());
            for c in convs.iter().take(15) {
                let target_sym = c["target_symbol"].as_str().unwrap_or("?");
                let target_file = c["target_file"].as_str().unwrap_or("");
                let count = c["entries"].as_array().map(|a| a.len()).unwrap_or(0);
                if target_file.is_empty() {
                    let _ = writeln!(text, "  {} <- {} entrypoint(s)", target_sym, count);
                } else {
                    let _ = writeln!(
                        text,
                        "  {} ({}) <- {} entrypoint(s)",
                        target_sym, target_file, count
                    );
                }
            }
        }

        if let Some(drifts) = pipeline_summary["paramSyntaxDrifts"].as_array()
            && !drifts.is_empty()
        {
            let _ = writeln!(text, "\nParam Syntax Drifts ({}):", drifts.len());
            for d in drifts.iter().take(10) {
                let path = d["canonical_path"].as_str().unwrap_or("?");
                let detail = d["detail"].as_str().unwrap_or("");
                let _ = writeln!(text, "  [info] param_syntax_drift {} ({})", path, detail);
            }
        }

        print!("{}", crate::output_budget::cap(&text));
    }

    DispatchResult::Exit(0)
}

/// Handle the insights command - AI insights summary
pub fn handle_insights_command(opts: &InsightsOptions, global: &GlobalOptions) -> DispatchResult {
    use crate::analyzer::coverage::compute_command_gaps_with_confidence;
    use crate::analyzer::insights::collect_ai_insights;
    use crate::analyzer::root_scan::scan_results_from_snapshot;
    use std::path::Path;

    let spinner = if !global.quiet && !global.json {
        Some(Spinner::new("Collecting insights..."))
    } else {
        None
    };

    let root = opts
        .roots
        .first()
        .map(|p| p.as_path())
        .unwrap_or(Path::new("."));

    let snapshot = match load_or_create_snapshot(root, global) {
        Ok(s) => s,
        Err(e) => {
            if let Some(s) = spinner {
                s.finish_error(&format!("Failed to load snapshot: {}", e));
            } else {
                eprintln!("[loct][error] {}", e);
            }
            return DispatchResult::Exit(1);
        }
    };

    let scan_results = scan_results_from_snapshot(&snapshot);
    let mut dups = Vec::new();
    let mut cascades = Vec::new();
    for ctx in &scan_results.contexts {
        dups.extend(ctx.filtered_ranked.clone());
        cascades.extend(ctx.cascades.clone());
    }

    let focus = None;
    let exclude = None;
    let (missing_handlers, unused_handlers) = compute_command_gaps_with_confidence(
        &scan_results.global_fe_commands,
        &scan_results.global_be_commands,
        &focus,
        &exclude,
        &scan_results.global_analyses,
    );

    let insights = collect_ai_insights(
        &scan_results.global_analyses,
        &dups,
        &cascades,
        &missing_handlers,
        &unused_handlers,
    );

    if let Some(s) = spinner {
        s.finish_success(&format!("Found {} insight(s)", insights.len()));
    }

    if global.json {
        match serde_json::to_string_pretty(&insights) {
            Ok(json) => println!("{}", json),
            Err(e) => {
                eprintln!("[loct][error] Failed to serialize insights: {}", e);
                return DispatchResult::Exit(1);
            }
        }
    } else if insights.is_empty() {
        println!("[loct][insights] No insights found");
    } else {
        println!("Insights:");
        for insight in &insights {
            println!(
                "  - [{}] {}: {}",
                insight.severity.to_uppercase(),
                insight.title,
                insight.message
            );
        }
    }

    DispatchResult::Exit(0)
}

/// Handle the manifests command - show manifest summaries
pub fn handle_manifests_command(opts: &ManifestsOptions, global: &GlobalOptions) -> DispatchResult {
    use std::path::Path;

    let spinner = if !global.quiet && !global.json {
        Some(Spinner::new("Loading manifest summaries..."))
    } else {
        None
    };

    let root = opts
        .roots
        .first()
        .map(|p| p.as_path())
        .unwrap_or(Path::new("."));

    let snapshot = match load_or_create_snapshot(root, global) {
        Ok(s) => s,
        Err(e) => {
            if let Some(s) = spinner {
                s.finish_error(&format!("Failed to load snapshot: {}", e));
            } else {
                eprintln!("[loct][error] {}", e);
            }
            return DispatchResult::Exit(1);
        }
    };

    if let Some(s) = spinner {
        s.finish_success("Manifest summaries ready");
    }

    let mut manifests = snapshot.metadata.manifest_summary.clone();
    let nested = nested_cargo_manifests(&snapshot, &manifests);
    manifests.extend(nested);

    if global.json {
        match serde_json::to_string_pretty(&manifests) {
            Ok(json) => println!("{}", json),
            Err(e) => {
                eprintln!(
                    "[loct][error] Failed to serialize manifest summaries: {}",
                    e
                );
                return DispatchResult::Exit(1);
            }
        }
    } else if manifests.is_empty() {
        println!("[loct][manifests] No manifest summaries found");
    } else {
        println!("Manifest summaries:");
        for manifest in &manifests {
            println!("  Root: {}", manifest.root);
            if let Some(pkg) = &manifest.package_json {
                println!(
                    "    package.json: {}",
                    pkg.name.clone().unwrap_or_else(|| "<unnamed>".to_string())
                );
            }
            if let Some(cargo) = &manifest.cargo_toml {
                println!(
                    "    Cargo.toml: {}",
                    cargo
                        .package_name
                        .clone()
                        .unwrap_or_else(|| "<unnamed>".to_string())
                );
            }
            if let Some(py) = &manifest.pyproject_toml {
                let name = py
                    .project_name
                    .clone()
                    .or_else(|| py.poetry_name.clone())
                    .unwrap_or_else(|| "<unnamed>".to_string());
                println!("    pyproject.toml: {}", name);
            }
        }
    }

    DispatchResult::Exit(0)
}

/// Cargo manifests below the scan roots that the per-root summary does not
/// cover: workspace members, crates under a virtual workspace and standalone
/// nested crates. Derived at query time from the indexed `Cargo.toml` files,
/// so the persisted snapshot metadata (entrypoint drift, dead-code runtime
/// roots) is unchanged.
fn nested_cargo_manifests(
    snapshot: &crate::snapshot::Snapshot,
    known: &[crate::snapshot::ManifestSummary],
) -> Vec<crate::snapshot::ManifestSummary> {
    let Some(root) = snapshot
        .metadata
        .roots
        .first()
        .map(std::path::PathBuf::from)
    else {
        return Vec::new();
    };
    let known_roots: std::collections::HashSet<String> = known
        .iter()
        .map(|summary| summary.root.trim_end_matches('/').to_string())
        .collect();
    let mut dirs = std::collections::BTreeSet::new();
    for file in &snapshot.files {
        let path = file.path.replace('\\', "/");
        let Some(dir) = path.strip_suffix("Cargo.toml") else {
            continue;
        };
        // Whole file name only (`fooCargo.toml` is not a manifest) and the
        // root manifest is already summarised.
        if !dir.ends_with('/') {
            continue;
        }
        dirs.insert(root.join(dir.trim_end_matches('/')));
    }
    dirs.into_iter()
        .filter(|dir| !known_roots.contains(dir.display().to_string().trim_end_matches('/')))
        .map(|dir| crate::analyzer::manifests::summarize_manifests(&dir))
        .filter(|summary| summary.cargo_toml.is_some())
        .collect()
}

/// Handle the cycles command - detect circular imports
pub fn handle_cycles_command(opts: &CyclesOptions, global: &GlobalOptions) -> DispatchResult {
    use crate::analyzer::cycles::{
        CycleCompilability, find_cycles_classified_with_lazy, print_cycles_classified,
        print_cycles_classified_legacy,
    };
    use std::path::PathBuf;

    // Show spinner unless in quiet/json mode
    let spinner = if !global.quiet && !global.json {
        Some(Spinner::new("Detecting circular imports..."))
    } else {
        None
    };

    // Load snapshot (auto-scan if missing) using ALL provided roots.
    let roots: Vec<PathBuf> = if opts.roots.is_empty() {
        vec![PathBuf::from(".")]
    } else {
        opts.roots.clone()
    };

    let snapshot = match load_or_create_snapshot_for_roots(&roots, global) {
        Ok(s) => s,
        Err(e) => {
            if let Some(s) = spinner {
                s.finish_error(&format!("Failed to load snapshot: {}", e));
            } else {
                eprintln!("[loct][error] {}", e);
            }
            return DispatchResult::Exit(1);
        }
    };

    // Extract edges from snapshot
    let edges: Vec<(String, String, String)> = snapshot
        .edges
        .iter()
        .map(|e| (e.from.clone(), e.to.clone(), e.label.clone()))
        .collect();

    // Find and classify cycles
    let (mut classified_cycles, mut classified_lazy_cycles) =
        find_cycles_classified_with_lazy(&edges);
    let view = crate::suppressions::ReviewedView::for_snapshot(&snapshot);
    classified_cycles.retain(|cycle| !view.cycle_suppressed(&cycle.nodes));
    classified_lazy_cycles.retain(|cycle| !view.cycle_suppressed(&cycle.nodes));

    // Filter to breaking-only if requested
    if opts.breaking_only {
        classified_cycles.retain(|c| c.compilability == CycleCompilability::Breaking);
    }

    // `follow cycles --limit` bounds the whole classified universe, including
    // fixture and diamond families. Standalone `cycles` leaves limit unset.
    let cycle_total = classified_cycles.len();
    if opts.limit.is_some() {
        classified_cycles.sort_by(|a, b| a.nodes.cmp(&b.nodes).then(a.pattern.cmp(&b.pattern)));
        classified_cycles.truncate(opts.limit.unwrap_or(cycle_total));
    }
    let cycle_returned = classified_cycles.len();

    // Artifact fence (default-on, human output): cycles living entirely in
    // fixtures/vendored/generated files are intentional test inputs, not
    // production regressions. They move to their own "Fixture cycles"
    // section instead of leading the main result. JSON keeps the full set —
    // each cycle already carries its `fixture` provenance flag.
    let mut fixture_cycles: Vec<crate::analyzer::cycles::ClassifiedCycle> = Vec::new();
    if !opts.include_artifacts && !global.json {
        use crate::analyzer::classify::artifact_class;
        let (fenced, product): (Vec<_>, Vec<_>) = classified_cycles.into_iter().partition(|c| {
            c.fixture
                || (!c.nodes.is_empty()
                    && c.nodes
                        .iter()
                        .all(|node| artifact_class(node, None).is_artifact()))
        });
        classified_cycles = product;
        fixture_cycles = fenced;
    }

    // Count by compilability for spinner message
    let bidirectional_count = classified_cycles
        .iter()
        .filter(|c| c.compilability == CycleCompilability::Breaking)
        .count();
    let structural_count = classified_cycles
        .iter()
        .filter(|c| c.compilability == CycleCompilability::Structural)
        .count();
    let diamond_count = classified_cycles
        .iter()
        .filter(|c| c.compilability == CycleCompilability::DiamondDependency)
        .count();

    if let Some(s) = spinner {
        if opts.breaking_only {
            s.finish_success(&format!(
                "Found {} high-risk cycle(s) (filtered from {} total)",
                bidirectional_count,
                bidirectional_count + structural_count + diamond_count
            ));
        } else {
            s.finish_success(&format!(
                "Found {} cycle(s) ({} breaking, {} structural, {} diamond)",
                classified_cycles.len(),
                bidirectional_count,
                structural_count,
                diamond_count
            ));
        }
    }

    // Output results
    let json_output = global.json;

    if json_output {
        let mut payload = serde_json::json!({ "classifiedCycles": classified_cycles });
        if let Some(limit) = opts.limit {
            payload["page"] = serde_json::json!({
                "semantics": "global",
                "limit": limit,
                "returned": cycle_returned,
                "total": cycle_total,
                "omitted": cycle_total.saturating_sub(cycle_returned),
                "has_more": cycle_returned < cycle_total,
            });
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string())
        );
    } else {
        if opts.limit.is_some() {
            println!(
                "Cycle selection: {cycle_returned} of {cycle_total} (global --limit; {} omitted)",
                cycle_total.saturating_sub(cycle_returned)
            );
        }
        if opts.legacy_format {
            print_cycles_classified_legacy(&classified_cycles, false);
        } else {
            print_cycles_classified(&classified_cycles, false);
        }
    }

    // Fenced fixture/artifact cycles: separate section, never silent.
    if !fixture_cycles.is_empty() && !json_output {
        println!("\nFixture cycles ({}):", fixture_cycles.len());
        println!(
            "  (Cycles living entirely in fixtures/vendored/generated files — intentional test inputs, not production regressions. Use --include-artifacts to merge them into the main result.)"
        );
        if opts.legacy_format {
            print_cycles_classified_legacy(&fixture_cycles, false);
        } else {
            print_cycles_classified(&fixture_cycles, false);
        }
    }

    if !classified_lazy_cycles.is_empty() && !json_output && !opts.breaking_only {
        println!("\nLazy circular imports (info):");
        println!(
            "  Detected via imports inside functions/methods; usually safe but review if init order matters."
        );
        if opts.legacy_format {
            print_cycles_classified_legacy(&classified_lazy_cycles, false);
        } else {
            print_cycles_classified(&classified_lazy_cycles, false);
        }

        // Show the lazy edges that participated (sample)
        let lazy_edges: Vec<_> = edges
            .iter()
            .filter(|(_, _, kind)| kind.contains("lazy"))
            .take(5)
            .collect();
        if !lazy_edges.is_empty() {
            println!("  Lazy edges (sample):");
            for (from, to, kind) in lazy_edges {
                println!("    {} -> {} [{}]", from, to, kind);
            }
        }
    }

    // Exit code: 1 if there are high-risk cycles (for CI use)
    if bidirectional_count > 0 && opts.breaking_only {
        DispatchResult::Exit(1)
    } else {
        DispatchResult::Exit(0)
    }
}

/// Handle the trace command - Tauri/IPC handler tracing
///
/// Uses snapshot's command_bridges for fast lookup (auto-creates snapshot if missing)
pub fn handle_trace_command(opts: &TraceOptions, global: &GlobalOptions) -> DispatchResult {
    use std::path::Path;

    let spinner = if !global.quiet && !global.json {
        Some(Spinner::new(&format!(
            "Tracing handler '{}'...",
            opts.handler
        )))
    } else {
        None
    };

    // Load snapshot (auto-scan if missing)
    let root = opts
        .roots
        .first()
        .map(|p| p.as_path())
        .unwrap_or(Path::new("."));

    let snapshot = match load_or_create_snapshot(root, global) {
        Ok(s) => s,
        Err(e) => {
            if let Some(s) = spinner {
                s.finish_error(&format!("Failed to load snapshot: {}", e));
            } else {
                eprintln!("[loct][error] {}", e);
            }
            return DispatchResult::Exit(1);
        }
    };

    // Find matching command bridges (case-insensitive partial match)
    let handler_lower = opts.handler.to_lowercase();
    let matching_bridges: Vec<_> = snapshot
        .command_bridges
        .iter()
        .filter(|b| b.name.to_lowercase().contains(&handler_lower))
        .collect();

    if let Some(s) = spinner {
        s.finish_success("Trace complete");
    }

    // Output results
    if global.json {
        let json_output = serde_json::json!({
            "query": opts.handler,
            "matches": matching_bridges.iter().map(|b| {
                serde_json::json!({
                    "name": b.name,
                    "has_handler": b.has_handler,
                    "is_called": b.is_called,
                    "backend_handler": b.backend_handler,
                    "frontend_calls": b.frontend_calls,
                    "verdict": if !b.has_handler && b.is_called {
                        "MISSING"
                    } else if b.has_handler && !b.is_called {
                        "UNUSED"
                    } else if b.has_handler && b.is_called {
                        "OK"
                    } else {
                        "UNKNOWN"
                    }
                })
            }).collect::<Vec<_>>()
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&json_output).unwrap_or_default()
        );
    } else if matching_bridges.is_empty() {
        println!("\nNo command bridges found matching '{}'", opts.handler);
        println!("\nAvailable commands (sample):");
        for bridge in snapshot.command_bridges.iter().take(10) {
            println!("  - {}", bridge.name);
        }
        if snapshot.command_bridges.len() > 10 {
            println!("  ... and {} more", snapshot.command_bridges.len() - 10);
        }
    } else {
        println!(
            "\nTrace for '{}' ({} match(es)):\n",
            opts.handler,
            matching_bridges.len()
        );
        for bridge in &matching_bridges {
            let verdict = if !bridge.has_handler && bridge.is_called {
                "MISSING"
            } else if bridge.has_handler && !bridge.is_called {
                "UNUSED"
            } else if bridge.has_handler && bridge.is_called {
                "OK"
            } else {
                "?"
            };
            println!("  [{}] {}", verdict, bridge.name);
            if let Some((ref file, line)) = bridge.backend_handler {
                println!("    Backend: {}:{}", file, line);
            } else {
                println!("    Backend: (not found)");
            }
            if bridge.frontend_calls.is_empty() {
                println!("    Frontend: (no calls)");
            } else {
                println!("    Frontend calls ({}):", bridge.frontend_calls.len());
                for (file, line) in bridge.frontend_calls.iter().take(5) {
                    println!("      {}:{}", file, line);
                }
                if bridge.frontend_calls.len() > 5 {
                    println!("      ... and {} more", bridge.frontend_calls.len() - 5);
                }
            }
            if !bridge.has_handler && bridge.is_called {
                println!(
                    "    [!] Frontend calls invoke('{}') but no backend handler found.",
                    bridge.name
                );
                println!(
                    "    Fix: Add #[tauri::command] pub async fn {}(...) in src-tauri/",
                    bridge.name
                );
            } else if bridge.has_handler && !bridge.is_called {
                println!("    [i] Handler defined but not called from frontend.");
                println!(
                    "    Consider: Remove if unused, or add invoke('{}') call.",
                    bridge.name
                );
            } else if bridge.has_handler && bridge.is_called {
                // The broken cases spelled out their verdict; the healthy one
                // printed two coordinates and left the reader to infer the
                // wiring. State it — that verdict is the whole point of trace.
                // Scope note: CommandBridge proves handler-exists + frontend
                // -invokes, NOT presence in invoke_handler![]; unregistered
                // handlers are a separate finding, so we do not claim it here.
                println!(
                    "    [OK] wired end-to-end: backend handler defined and reached by \
frontend invoke('{}').",
                    bridge.name
                );
            }
            println!();
        }
    }

    DispatchResult::Exit(0)
}

/// Handle the commands command - show Tauri command bridges
pub fn handle_commands_command(opts: &CommandsOptions, global: &GlobalOptions) -> DispatchResult {
    use crate::analyzer::pipelines::{InvokeArgValidation, validate_invoke_args};
    use std::collections::{HashMap, HashSet};
    use std::path::Path;

    // Show spinner unless in quiet/json mode
    let spinner = if !global.quiet && !global.json {
        Some(Spinner::new("Analyzing Tauri commands..."))
    } else {
        None
    };

    // Load snapshot (auto-scan if missing)
    let root = opts
        .roots
        .first()
        .map(|p| p.as_path())
        .unwrap_or(Path::new("."));

    let snapshot = match load_or_create_snapshot(root, global) {
        Ok(s) => s,
        Err(e) => {
            if let Some(s) = spinner {
                s.finish_error(&format!("Failed to load snapshot: {}", e));
            } else {
                eprintln!("[loct][error] {}", e);
            }
            return DispatchResult::Exit(1);
        }
    };

    let tauri_present = crate::analyzer::for_ai::has_tauri_stack(&snapshot.files);
    let is_code_repo = snapshot.files.iter().any(|f| {
        matches!(
            f.language.as_str(),
            "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "swift" | "rs" | "rust" | "py" | "python"
        )
    });

    // Collect unconfirmed_import call sites (Level 2 anti-FP gate, e.g. standalone `.mjs` scripts)
    let mut unconfirmed_calls: HashSet<(String, usize)> = HashSet::new();
    let mut confirmed_calls_by_loc: HashMap<(&str, usize), Vec<&crate::types::CommandRef>> =
        HashMap::new();
    let mut handlers_by_loc: HashMap<(&str, usize), &crate::types::CommandRef> = HashMap::new();

    for file in &snapshot.files {
        for call in &file.command_calls {
            if call.unconfirmed_import {
                unconfirmed_calls.insert((file.path.clone(), call.line));
            } else {
                confirmed_calls_by_loc
                    .entry((file.path.as_str(), call.line))
                    .or_default()
                    .push(call);
            }
        }
        for handler in &file.command_handlers {
            handlers_by_loc.insert((file.path.as_str(), handler.line), handler);
        }
    }

    // Filter command bridges through Level 1 & Level 2 anti-FP gates
    let mut bridges: Vec<_> = if !tauri_present && is_code_repo {
        Vec::new()
    } else {
        snapshot
            .command_bridges
            .iter()
            .cloned()
            .filter_map(|mut b| {
                b.frontend_calls.retain(|(file, line)| {
                    confirmed_calls_by_loc.contains_key(&(file.as_str(), *line))
                        || !unconfirmed_calls.contains(&(file.clone(), *line))
                });
                b.is_called = !b.frontend_calls.is_empty();
                if !b.has_handler && !b.is_called {
                    None
                } else {
                    Some(b)
                }
            })
            .collect()
    };

    // Validate invoke() payload argument keys against #[tauri::command] parameter signatures
    let mut arg_anomalies: HashMap<String, Vec<InvokeArgValidation>> = HashMap::new();
    for bridge in &bridges {
        if !bridge.has_handler || !bridge.is_called {
            continue;
        }
        let Some((ref handler_file, handler_line)) = bridge.backend_handler else {
            continue;
        };
        let Some(&handler_ref) = handlers_by_loc.get(&(handler_file.as_str(), handler_line)) else {
            continue;
        };
        for (call_file, call_line) in &bridge.frontend_calls {
            let Some(calls) = confirmed_calls_by_loc.get(&(call_file.as_str(), *call_line)) else {
                continue;
            };
            for call_ref in calls {
                if let Err(Some(validation)) =
                    validate_invoke_args(call_file, call_ref, handler_file, handler_ref)
                {
                    arg_anomalies
                        .entry(bridge.name.clone())
                        .or_default()
                        .push(validation);
                }
            }
        }
    }

    // Apply name filter
    if let Some(ref filter) = opts.name_filter {
        bridges.retain(|b| b.name.contains(filter));
    }

    // Apply missing-only filter
    if opts.missing_only {
        bridges.retain(|b| !b.has_handler && b.is_called);
    }

    // Apply unused-only filter
    if opts.unused_only {
        bridges.retain(|b| b.has_handler && !b.is_called);
    }

    // Healthy bridges are the boring majority (60 KB of them on a mid-sized
    // app). The human view lists anomalies only and counts the rest; `--all`
    // restores the full roster, and `--json` always carries it.
    let matched_ok = bridges
        .iter()
        .filter(|b| command_bridge_status(b) == "OK" && !arg_anomalies.contains_key(&b.name))
        .count();
    let anomalies_only = !global.json && !opts.all;
    if anomalies_only {
        bridges.retain(|b| command_bridge_status(b) != "OK" || arg_anomalies.contains_key(&b.name));
    }

    // Apply limit if specified
    let total_before_limit = bridges.len();
    if let Some(limit) = opts.limit {
        bridges.truncate(limit);
    }

    if let Some(s) = spinner {
        if opts.limit.is_some() && total_before_limit > bridges.len() {
            s.finish_success(&format!(
                "Showing {} of {} command bridge(s)",
                bridges.len(),
                total_before_limit
            ));
        } else {
            s.finish_success(&format!("Found {} command bridge(s)", bridges.len()));
        }
    }

    // Output results
    if global.json {
        match serde_json::to_string_pretty(&bridges) {
            Ok(json) => println!("{}", json),
            Err(e) => {
                eprintln!("[loct][error] Failed to serialize command bridges: {}", e);
                return DispatchResult::Exit(1);
            }
        }
    } else {
        // Human-readable output
        let mut text = String::new();
        if bridges.is_empty() {
            text.push_str("No command bridge anomalies found matching criteria\n");
        } else {
            let label = if anomalies_only { "anomalies" } else { "total" };
            text.push_str(&format!(
                "Tauri Command Bridges ({} {}):\n\n",
                bridges.len(),
                label
            ));

            for bridge in &bridges {
                write_command_bridge_text(
                    &mut text,
                    bridge,
                    arg_anomalies
                        .get(&bridge.name)
                        .map(Vec::as_slice)
                        .unwrap_or(&[]),
                );
            }
        }
        if anomalies_only {
            text.push_str(&format!(
                "Matched OK: {matched_ok} (healthy bridges hidden; pass --all to list them)\n"
            ));
        }
        if let Some(tail) = more_tail(
            total_before_limit.saturating_sub(bridges.len()),
            "bridges",
            "pass --all or --limit <N>",
        ) {
            text.push_str(&tail);
            text.push('\n');
        }
        print!("{}", crate::output_budget::cap(&text));
    }

    DispatchResult::Exit(0)
}

/// `MISSING` / `UNUSED` / `OK` / `?` (neither side present: a name mismatch).
fn command_bridge_status(bridge: &crate::snapshot::CommandBridge) -> &'static str {
    if !bridge.has_handler && bridge.is_called {
        "MISSING"
    } else if bridge.has_handler && !bridge.is_called {
        "UNUSED"
    } else if bridge.has_handler && bridge.is_called {
        "OK"
    } else {
        "?"
    }
}

fn write_command_bridge_text(
    out: &mut String,
    bridge: &crate::snapshot::CommandBridge,
    arg_mismatches: &[crate::analyzer::pipelines::InvokeArgValidation],
) {
    use std::fmt::Write as _;

    let status = if !arg_mismatches.is_empty() && command_bridge_status(bridge) == "OK" {
        "ARG_MISMATCH"
    } else {
        command_bridge_status(bridge)
    };
    let _ = writeln!(out, "  [{}] {}", status, bridge.name);

    for mismatch in arg_mismatches {
        let _ = writeln!(
            out,
            "    [!] Arg contract mismatch at {}:{} vs {}:{}: {}",
            mismatch.call_file,
            mismatch.call_line,
            mismatch.handler_file,
            mismatch.handler_line,
            mismatch.detail
        );
    }

    if !bridge.frontend_calls.is_empty() {
        let _ = writeln!(out, "    Frontend calls ({}):", bridge.frontend_calls.len());
        for (file, line) in bridge.frontend_calls.iter().take(3) {
            let _ = writeln!(out, "      {}:{}", file, line);
        }
        if bridge.frontend_calls.len() > 3 {
            let _ = writeln!(
                out,
                "      ... and {} more",
                bridge.frontend_calls.len() - 3
            );
        }
    }

    if let Some((ref backend_file, backend_line)) = bridge.backend_handler {
        let _ = writeln!(out, "    Backend: {}:{}", backend_file, backend_line);
    }

    if !bridge.has_handler && bridge.is_called {
        let _ = writeln!(
            out,
            "    [!] Why: Frontend calls invoke('{}') but no #[tauri::command] found in Rust.",
            bridge.name
        );
        let _ = writeln!(
            out,
            "    Impact: This command will fail at runtime with 'command not found' error."
        );
        if let Some((file, line)) = bridge.frontend_calls.first() {
            let _ = writeln!(out, "    First callsite: {}:{}", file, line);
        }
        let _ = writeln!(
            out,
            "    Suggested fix: Add handler to src-tauri/src/commands/ and register in invoke_handler![]"
        );
        let _ = writeln!(
            out,
            "    Stub: #[tauri::command] pub async fn {}(...) -> Result<(), String> {{ todo!() }}",
            bridge.name
        );
    } else if bridge.has_handler && !bridge.is_called {
        let _ = writeln!(
            out,
            "    [i] Why: #[tauri::command] defined but no invoke('{}') calls found in frontend.",
            bridge.name
        );
        let _ = writeln!(
            out,
            "    Consider: If intentionally unused, remove handler. If needed, add frontend call."
        );
    }

    out.push('\n');
}

/// Handle the events command - analyze event flow
pub fn handle_events_command(opts: &EventsOptions, global: &GlobalOptions) -> DispatchResult {
    use std::path::Path;

    // Show spinner unless in quiet/json mode
    let spinner = if !global.quiet && !global.json {
        Some(Spinner::new("Analyzing event flow..."))
    } else {
        None
    };

    // Load snapshot (auto-scan if missing)
    let root = opts
        .roots
        .first()
        .map(|p| p.as_path())
        .unwrap_or(Path::new("."));

    let mut snapshot = match load_or_create_snapshot(root, global) {
        Ok(s) => s,
        Err(e) => {
            if let Some(s) = spinner {
                s.finish_error(&format!("Failed to load snapshot: {}", e));
            } else {
                eprintln!("[loct][error] {}", e);
            }
            return DispatchResult::Exit(1);
        }
    };

    // Artifact fence (default-on): event bridges whose every emit/listen
    // location sits in vendored/minified/fixture/generated files are parser
    // noise (e.g. `.emit(` tokens inside cytoscape.min.js), not product
    // event flow. `--include-artifacts` restores them.
    let fence = if opts.include_artifacts {
        crate::analyzer::classify::ArtifactFenceStats::default()
    } else {
        crate::analyzer::classify::filter_event_bridges(
            &mut snapshot.event_bridges,
            &snapshot.files,
        )
    };

    // Level 1 Tauri anti-FP gate: non-Tauri source repos (e.g. ClipDo) must
    // not surface generic `.emit()` / logger / Swift tokens as Tauri IPC ghosts.
    let tauri_present = crate::analyzer::for_ai::has_tauri_stack(&snapshot.files);
    let is_code_repo = snapshot.files.iter().any(|f| {
        matches!(
            f.language.as_str(),
            "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "swift" | "rs" | "rust" | "py" | "python"
        )
    });
    if !tauri_present && is_code_repo {
        snapshot.event_bridges.clear();
    }

    let mut symbol_events = collect_symbol_runtime_events(&snapshot);
    let channel_summary = summarize_channels(&snapshot);
    let total_events = snapshot.event_bridges.len() + symbol_events.len();
    let mut nested_events_truncated = false;
    if let Some(limit) = opts.limit {
        snapshot.event_bridges.truncate(limit);
        let remaining = limit.saturating_sub(snapshot.event_bridges.len());
        symbol_events.truncate(remaining);
        for bridge in &mut snapshot.event_bridges {
            nested_events_truncated |= bridge.emits.len() > limit || bridge.listens.len() > limit;
            bridge.emits.truncate(limit);
            bridge.listens.truncate(limit);
        }
        for event in &mut symbol_events {
            nested_events_truncated |= event.emits.len() > limit
                || event.observes.len() > limit
                || event.selectors.len() > limit;
            event.emits.truncate(limit);
            event.observes.truncate(limit);
            event.selectors.truncate(limit);
        }
    }
    let returned_events = snapshot.event_bridges.len() + symbol_events.len();

    if let Some(s) = spinner {
        s.finish_success(&format!(
            "Found {} event bridge(s)",
            snapshot.event_bridges.len() + symbol_events.len()
        ));
    }

    // Output results
    if global.json {
        let payload = if let Some(limit) = opts.limit {
            serde_json::json!({
                "event_bridges": snapshot.event_bridges,
                "symbol_events": symbol_events,
                "channels": channel_summary,
                "page": {
                    "semantics": "global",
                    "limit": limit,
                    "returned": returned_events,
                    "total": total_events,
                    "has_more": returned_events < total_events,
                    "nested_item_limit": limit,
                    "nested_truncated": nested_events_truncated,
                }
            })
        } else if symbol_events.is_empty() {
            serde_json::json!(snapshot.event_bridges)
        } else {
            serde_json::json!({
                "event_bridges": snapshot.event_bridges,
                "symbol_events": symbol_events,
                "channels": channel_summary,
            })
        };
        match serde_json::to_string_pretty(&payload) {
            Ok(json) => println!("{}", json),
            Err(e) => {
                eprintln!("[loct][error] Failed to serialize events: {}", e);
                return DispatchResult::Exit(1);
            }
        }
    } else {
        // Group events by pattern
        let fe_sync_events: Vec<_> = snapshot
            .event_bridges
            .iter()
            .filter(|e| e.is_fe_sync)
            .collect();
        let other_events: Vec<_> = snapshot
            .event_bridges
            .iter()
            .filter(|e| !e.is_fe_sync)
            .collect();

        // If --fe-sync flag, only show FE↔FE events
        if opts.fe_sync {
            if fe_sync_events.is_empty() {
                println!("No FE↔FE sync events found");
            } else {
                println!("FE↔FE Sync Events ({}):", fe_sync_events.len());
                println!("  (Window sync pattern: emit and listen both in frontend)\n");

                for event in &fe_sync_events {
                    println!("  Event: {}", event.name);

                    if event.same_file_sync {
                        println!("    Pattern: Same-file sync (emit+listen in same file)");
                    }

                    if !event.emits.is_empty() {
                        println!("    Emit locations ({}):", event.emits.len());
                        for (file, line, kind) in event.emits.iter().take(3) {
                            println!("      {}:{} [{}]", file, line, kind);
                        }
                        if event.emits.len() > 3 {
                            println!("      ... and {} more", event.emits.len() - 3);
                        }
                    }

                    if !event.listens.is_empty() {
                        println!("    Listen locations ({}):", event.listens.len());
                        for (file, line) in event.listens.iter().take(3) {
                            println!("      {}:{}", file, line);
                        }
                        if event.listens.len() > 3 {
                            println!("      ... and {} more", event.listens.len() - 3);
                        }
                    }

                    println!();
                }
            }
        } else {
            // Show all events, with FE↔FE sync clearly marked
            if snapshot.event_bridges.is_empty() {
                if symbol_events.is_empty() {
                    println!("No event bridges found");
                } else {
                    print_symbol_runtime_events(&symbol_events);
                }
            } else {
                println!("Event Bridges Analysis:\n");

                // Show FE↔FE sync events first if any exist
                if !fe_sync_events.is_empty() {
                    println!("FE↔FE Sync Events ({}):", fe_sync_events.len());
                    println!("  (Window sync: emit+listen both in frontend, not orphans)\n");

                    for event in &fe_sync_events {
                        println!(
                            "  {} {}",
                            event.name,
                            if event.same_file_sync {
                                "(same file)"
                            } else {
                                ""
                            }
                        );

                        if !event.emits.is_empty() {
                            println!(
                                "    Emit: {}",
                                event
                                    .emits
                                    .iter()
                                    .map(|(f, l, _)| format!("{}:{}", f, l))
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            );
                        }

                        if !event.listens.is_empty() {
                            println!(
                                "    Listen: {}",
                                event
                                    .listens
                                    .iter()
                                    .map(|(f, l)| format!("{}:{}", f, l))
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            );
                        }

                        println!();
                    }
                }

                // Show other events
                if !other_events.is_empty() {
                    if !fe_sync_events.is_empty() {
                        println!("Other Events ({}):\n", other_events.len());
                    } else {
                        println!("Found {} event bridge(s):\n", other_events.len());
                    }

                    for event in &other_events {
                        println!("  Event: {}", event.name);

                        if !event.emits.is_empty() {
                            println!("    Emit locations ({}):", event.emits.len());
                            for (file, line, kind) in event.emits.iter().take(3) {
                                println!("      {}:{} [{}]", file, line, kind);
                            }
                            if event.emits.len() > 3 {
                                println!("      ... and {} more", event.emits.len() - 3);
                            }
                        }

                        if !event.listens.is_empty() {
                            println!("    Listen locations ({}):", event.listens.len());
                            for (file, line) in event.listens.iter().take(3) {
                                println!("      {}:{}", file, line);
                            }
                            if event.listens.len() > 3 {
                                println!("      ... and {} more", event.listens.len() - 3);
                            }
                        }

                        // Highlight potential issues (not FE↔FE sync)
                        if event.emits.is_empty() {
                            println!("    [!] No indexed emitter found; REVIEW runtime emitters");
                        }
                        if event.listens.is_empty() {
                            println!("    [!] No indexed listener found; REVIEW runtime consumers");
                        }

                        println!();
                    }
                }

                if !symbol_events.is_empty() {
                    print_symbol_runtime_events(&symbol_events);
                }
            }
        }
    }

    if !global.json && opts.limit.is_some() {
        if returned_events < total_events {
            println!(
                "{} additional event group(s) omitted by the global --limit",
                total_events - returned_events
            );
        }
        if nested_events_truncated {
            println!("Nested event locations were also capped by --limit");
        }
    }

    // Rust channels are the backend's own bus; name them next to the
    // Tauri bridges instead of letting `loct events` read as "no events".
    if !global.json && (channel_summary.channels > 0 || channel_summary.unresolved > 0) {
        println!(
            "Rust channels: {} tracked ({} with both sides observed, {} send-only, {} recv-only, {} created-only, {} unresolved endpoints; lexical observations, runtime unproven) — endpoints: `loct pipelines --json` → channels",
            channel_summary.channels,
            channel_summary.observed_both,
            channel_summary.send_only,
            channel_summary.recv_only,
            channel_summary.created_only,
            channel_summary.unresolved
        );
    }

    // Zero silent cuts: always surface what the artifact fence removed.
    if !fence.is_empty() {
        if global.json {
            eprintln!("[loct] {}", fence.summary_line());
        } else {
            println!(
                "{} (use --include-artifacts to inspect)",
                fence.summary_line()
            );
        }
    }

    DispatchResult::Exit(0)
}

/// Snapshot-wide Rust channel accounting for `loct events`.
#[derive(Debug, Clone, Default, serde::Serialize)]
struct ChannelSummary {
    channels: usize,
    observed_both: usize,
    send_only: usize,
    recv_only: usize,
    created_only: usize,
    unresolved: usize,
}

fn summarize_channels(snapshot: &crate::snapshot::Snapshot) -> ChannelSummary {
    use std::collections::BTreeMap;
    // name → (sends, recvs)
    let mut by_name: BTreeMap<(&str, &str), (usize, usize)> = BTreeMap::new();
    let mut summary = ChannelSummary::default();
    for file in &snapshot.files {
        for op in &file.channel_ops {
            if op.inferred || op.name.starts_with("channel:?") {
                summary.unresolved += 1;
                continue;
            }
            let entry = by_name
                .entry((file.path.as_str(), op.name.as_str()))
                .or_default();
            match op.op.as_str() {
                "send" => entry.0 += 1,
                "recv" => entry.1 += 1,
                _ => {}
            }
        }
    }
    summary.channels = by_name.len();
    for (sends, recvs) in by_name.values() {
        match (sends > &0, recvs > &0) {
            (true, true) => summary.observed_both += 1,
            (true, false) => summary.send_only += 1,
            (false, true) => summary.recv_only += 1,
            (false, false) => summary.created_only += 1,
        }
    }
    summary
}

#[derive(Debug, Clone, serde::Serialize)]
struct SymbolRuntimeEvent {
    name: String,
    emits: Vec<SymbolRuntimeLocation>,
    observes: Vec<SymbolRuntimeLocation>,
    selectors: Vec<SymbolRuntimeLocation>,
}

#[derive(Debug, Clone, serde::Serialize)]
struct SymbolRuntimeLocation {
    file: String,
    line: usize,
    kind: String,
    confidence: String,
}

fn collect_symbol_runtime_events(snapshot: &crate::snapshot::Snapshot) -> Vec<SymbolRuntimeEvent> {
    use crate::symbols::SymbolEdgeKind;
    use std::collections::HashMap;

    let Some(graph) = snapshot.symbol_graph.as_ref() else {
        return Vec::new();
    };
    let nodes: HashMap<_, _> = graph
        .symbols
        .iter()
        .map(|node| (node.id.as_str(), node))
        .collect();
    let mut events: HashMap<String, SymbolRuntimeEvent> = HashMap::new();

    for edge in &graph.edges {
        let is_runtime_event = matches!(
            edge.kind,
            SymbolEdgeKind::NotificationEmit
                | SymbolEdgeKind::NotificationObserve
                | SymbolEdgeKind::SelectorMessage
        );
        if !is_runtime_event {
            continue;
        }

        let Some(target) = nodes.get(edge.to.as_str()) else {
            continue;
        };
        let Some(source) = nodes.get(edge.from.as_str()) else {
            continue;
        };
        let location = SymbolRuntimeLocation {
            file: source
                .file
                .as_ref()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| "<unknown>".to_string()),
            line: source.range.map(|range| range.start_line).unwrap_or(0),
            kind: format!("{:?}", edge.kind),
            confidence: format!("{:?}", edge.confidence),
        };
        let event = events
            .entry(target.name.clone())
            .or_insert_with(|| SymbolRuntimeEvent {
                name: target.name.clone(),
                emits: Vec::new(),
                observes: Vec::new(),
                selectors: Vec::new(),
            });
        match edge.kind {
            SymbolEdgeKind::NotificationEmit => event.emits.push(location),
            SymbolEdgeKind::NotificationObserve => event.observes.push(location),
            SymbolEdgeKind::SelectorMessage => event.selectors.push(location),
            _ => {}
        }
    }

    let mut events: Vec<_> = events.into_values().collect();
    events.sort_by(|a, b| a.name.cmp(&b.name));
    events
}

fn print_symbol_runtime_events(events: &[SymbolRuntimeEvent]) {
    println!("Symbol Graph Runtime Events ({}):\n", events.len());
    for event in events {
        println!("  Event: {}", event.name);
        if !event.emits.is_empty() {
            println!("    Emit locations ({}):", event.emits.len());
            for loc in event.emits.iter().take(3) {
                println!(
                    "      {}:{} [{}; {}]",
                    loc.file, loc.line, loc.kind, loc.confidence
                );
            }
            if event.emits.len() > 3 {
                println!("      ... and {} more", event.emits.len() - 3);
            }
        }
        if !event.observes.is_empty() {
            println!("    Observe locations ({}):", event.observes.len());
            for loc in event.observes.iter().take(3) {
                println!(
                    "      {}:{} [{}; {}]",
                    loc.file, loc.line, loc.kind, loc.confidence
                );
            }
            if event.observes.len() > 3 {
                println!("      ... and {} more", event.observes.len() - 3);
            }
        }
        if !event.selectors.is_empty() {
            println!("    Selector messages ({}):", event.selectors.len());
            for loc in event.selectors.iter().take(3) {
                println!(
                    "      {}:{} [{}; {}]",
                    loc.file, loc.line, loc.kind, loc.confidence
                );
            }
            if event.selectors.len() > 3 {
                println!("      ... and {} more", event.selectors.len() - 3);
            }
        }
        println!();
    }
}

/// Handle the routes command - list backend/web routes (FastAPI/Flask/Hummingbird/Vapor/Node)
pub fn handle_routes_command(opts: &RoutesOptions, global: &GlobalOptions) -> DispatchResult {
    use crate::analyzer::pipelines::collect_unified_routes;
    use std::fmt::Write as _;
    use std::path::{Path, PathBuf};

    let spinner = if !global.quiet && !global.json {
        Some(Spinner::new("Detecting backend routes..."))
    } else {
        None
    };

    let roots: Vec<PathBuf> = if opts.roots.is_empty() {
        vec![PathBuf::from(".")]
    } else {
        opts.roots.clone()
    };
    let primary_root = roots.first().map(|p| p.as_path()).unwrap_or(Path::new("."));

    let snapshot = if roots.len() > 1 {
        load_or_create_snapshot_for_roots(&roots, global)
    } else {
        load_or_create_snapshot(primary_root, global)
    };
    let snapshot = match snapshot {
        Ok(s) => s,
        Err(e) => {
            if let Some(s) = spinner {
                s.finish_error(&format!("Failed to load snapshot: {}", e));
            } else {
                eprintln!("[loct][error] {}", e);
            }
            return DispatchResult::Exit(1);
        }
    };

    let disk_roots: Vec<PathBuf> = if snapshot.metadata.roots.is_empty() {
        roots.clone()
    } else {
        snapshot.metadata.roots.iter().map(PathBuf::from).collect()
    };
    let read_disk = |rel: &str| -> Option<String> {
        let raw = PathBuf::from(rel);
        if raw.is_absolute() && raw.exists() {
            return std::fs::read_to_string(raw).ok();
        }
        disk_roots
            .iter()
            .map(|r| r.join(rel))
            .find(|p| p.exists())
            .and_then(|p| std::fs::read_to_string(p).ok())
    };

    let (all_routes, drifts) = collect_unified_routes(&snapshot.files, &read_disk);
    let include_tests = opts.include_tests
        || global.include_ignored
        || std::env::var_os("LOCT_INCLUDE_TESTS").is_some();

    let framework_filter = opts.framework.as_ref().map(|f| f.to_lowercase());
    let path_filter = opts.path_filter.as_ref().map(|p| p.to_lowercase());

    let mut hidden_test_count = 0usize;
    let mut routes: Vec<serde_json::Value> = Vec::new();

    for r in all_routes {
        if let Some(ff) = &framework_filter
            && r.framework.to_lowercase() != *ff
        {
            continue;
        }
        if let Some(pf) = &path_filter {
            let path_match =
                r.path.to_lowercase().contains(pf) || r.normalized_path.to_lowercase().contains(pf);
            if !path_match && !r.file.to_lowercase().contains(pf) {
                continue;
            }
        }
        if r.is_test && !include_tests {
            hidden_test_count += 1;
            continue;
        }

        let auth_str = serde_json::to_value(r.auth)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_else(|| "unknown".to_string());

        routes.push(serde_json::json!({
            "framework": r.framework,
            "method": r.method,
            "path": r.path,
            "normalized_path": r.normalized_path,
            "handler": r.handler,
            "file": r.file,
            "line": r.line,
            "auth": auth_str,
            "is_test": r.is_test,
        }));
    }

    routes.sort_by(|a, b| {
        let af = a.get("framework").and_then(|v| v.as_str()).unwrap_or("");
        let bf = b.get("framework").and_then(|v| v.as_str()).unwrap_or("");
        let ap = a.get("path").and_then(|v| v.as_str()).unwrap_or("");
        let bp = b.get("path").and_then(|v| v.as_str()).unwrap_or("");
        let al = a.get("line").and_then(|v| v.as_u64()).unwrap_or(0);
        let bl = b.get("line").and_then(|v| v.as_u64()).unwrap_or(0);
        af.cmp(bf)
            .then_with(|| ap.cmp(bp))
            .then_with(|| al.cmp(&bl))
    });

    if let Some(s) = spinner {
        s.finish_success(&format!("Found {} route(s)", routes.len()));
    }

    if global.json {
        let output = serde_json::json!({
            "routes": routes,
            "param_syntax_drifts": drifts,
            "summary": {
                "count": routes.len(),
                "hidden_test_routes": hidden_test_count,
                "include_tests": include_tests,
                "param_syntax_drifts": drifts.len(),
            }
        });
        println!("{}", serde_json::to_string_pretty(&output).unwrap());
    } else if routes.is_empty() {
        if hidden_test_count > 0 {
            println!(
                "No production routes detected ({} [test] route(s) hidden; pass --include-ignored or LOCT_INCLUDE_TESTS=1).",
                hidden_test_count
            );
        } else {
            println!("No routes detected.");
        }
    } else {
        let mut text = String::new();
        let _ = writeln!(text, "Detected routes ({}):", routes.len());
        for r in &routes {
            let framework = r.get("framework").and_then(|v| v.as_str()).unwrap_or("-");
            let method = r.get("method").and_then(|v| v.as_str()).unwrap_or("-");
            let path = r
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or("(no path)");
            let file = r.get("file").and_then(|v| v.as_str()).unwrap_or("");
            let line = r.get("line").and_then(|v| v.as_u64()).unwrap_or(0);
            let handler = r
                .get("handler")
                .and_then(|v| v.as_str())
                .unwrap_or("(anon)");
            let auth = r.get("auth").and_then(|v| v.as_str()).unwrap_or("unknown");
            let is_test = r.get("is_test").and_then(|v| v.as_bool()).unwrap_or(false);
            let auth_tag = if auth != "unknown" {
                format!(" [{auth}]")
            } else {
                String::new()
            };
            let test_tag = if is_test { " [test]" } else { "" };
            let _ = writeln!(
                text,
                "  [{}] {} {}{}{} -> {}:{} ({})",
                framework, method, path, auth_tag, test_tag, file, line, handler
            );
        }
        if hidden_test_count > 0 {
            let _ = writeln!(
                text,
                "\n  ({} [test] route(s) excluded from prod output; pass --include-ignored or LOCT_INCLUDE_TESTS=1 to inspect)",
                hidden_test_count
            );
        }
        if !drifts.is_empty() {
            let _ = writeln!(text, "\nParam Syntax Drifts ({}):", drifts.len());
            for d in drifts.iter().take(15) {
                let _ = writeln!(
                    text,
                    "  [info] param_syntax_drift {} (router {} at {}:{} vs manifest {} at {}:{})",
                    d.normalized_path,
                    d.router_path,
                    d.router_file,
                    d.router_line,
                    d.manifest_path,
                    d.manifest_file,
                    d.manifest_line
                );
            }
        }
        let _ = writeln!(
            text,
            "\nTip: use --framework <name> or --path <substr> to filter."
        );
        print!("{}", crate::output_budget::cap(&text));
    }

    DispatchResult::Exit(0)
}

/// Handle the focus command - extract holographic context for a directory
pub fn handle_focus_command(opts: &FocusOptions, global: &GlobalOptions) -> DispatchResult {
    use crate::focuser::{FocusConfig, HolographicFocus};
    use std::path::Path;

    // Show spinner unless in quiet/json mode
    let spinner = if !global.quiet && !global.json {
        Some(Spinner::new("Analyzing directory..."))
    } else {
        None
    };

    // Load snapshot (auto-scan if missing)
    let root = opts.root.as_deref().unwrap_or(Path::new("."));

    let snapshot = match load_or_create_snapshot(root, global) {
        Ok(s) => s,
        Err(e) => {
            if let Some(s) = spinner {
                s.finish_error(&format!("Failed to load snapshot: {}", e));
            } else {
                eprintln!("[loct][error] {}", e);
            }
            return DispatchResult::Exit(1);
        }
    };

    let config = FocusConfig {
        include_consumers: opts.consumers,
        max_depth: opts.depth.unwrap_or(2),
        include_locals: opts.include_locals,
    };

    let target = if opts.target == "."
        || opts.target == "./"
        || opts.target.is_empty()
        || Path::new(&opts.target) == root
    {
        ".".to_string()
    } else if let Ok(rel) = Path::new(&opts.target).strip_prefix(root) {
        let rel_str = rel.to_string_lossy();
        if rel_str.is_empty() || rel_str == "." {
            ".".to_string()
        } else {
            rel_str.to_string()
        }
    } else if let (Ok(canon_target), Ok(canon_root)) =
        (Path::new(&opts.target).canonicalize(), root.canonicalize())
    {
        if canon_target == canon_root {
            ".".to_string()
        } else if let Ok(rel) = canon_target.strip_prefix(&canon_root) {
            let rel_str = rel.to_string_lossy();
            if rel_str.is_empty() || rel_str == "." {
                ".".to_string()
            } else {
                rel_str.to_string()
            }
        } else {
            opts.target.clone()
        }
    } else {
        opts.target.clone()
    };

    let focus = match HolographicFocus::from_path(&snapshot, &target, &config) {
        Some(f) => f,
        None => {
            // Distinguish a genuine wrong path from a correct path that is simply
            // parked outside the snapshot by .loctignore (private contributor feedback (not exported): example-app
            // docs/). When the latter, lead with the precise cause instead of
            // telling the user to "check the path".
            let ignore_hint = crate::fs_utils::loctignore_exclusion_hint(root, &opts.target);
            if let Some(s) = spinner {
                s.finish_error(&format!("No files found in directory '{}'", opts.target));
            }
            eprintln!();
            eprintln!("No files found in directory '{}'.", opts.target);
            eprintln!();
            if let Some(hint) = &ignore_hint {
                eprintln!("   {hint}");
                eprintln!(
                    "   (use `--full-scan` after editing .loctignore, or inspect the files directly)"
                );
            } else {
                eprintln!("   Possible causes:");
                eprintln!("   - Directory path is incorrect");
                eprintln!("   - Directory was added after last snapshot (run `loctree` to update)");
                eprintln!("   - All files in directory are excluded by .gitignore or .loctignore");
            }
            return DispatchResult::Exit(1);
        }
    };

    if let Some(s) = spinner {
        s.finish_success(&format!(
            "Found {} files in {}",
            focus.stats.core_files, opts.target
        ));
    }

    // Output results
    if global.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&focus.to_json()).unwrap_or_default()
        );
    } else {
        focus.print();
    }

    DispatchResult::Exit(0)
}

/// Distinct known-file dependency degree rows for hotspot detection: `(path, in_degree,
/// out_degree, loc)`, one row per file that exists in the snapshot.
///
/// F8 fixes three quiet bugs in what used to be inlined directly in
/// `handle_hotspots_command`:
/// - counts are now DISTINCT `(from, to)` pairs, not raw edges — two `use`
///   lines from the same file to the same target used to count as two
///   importers instead of one (data.rs: 122 edges vs 70 distinct importers);
/// - both edge endpoints must resolve to a real snapshot file — an edge into
///   a phantom node (an unresolved import target, e.g. a bare `"scripts"`
///   specifier that never resolved to a file) no longer counts and never
///   appears as a row;
/// - `loc` rides along so the JSON surface can report it (additive field).
fn compute_hotspot_rows(
    snapshot: &crate::snapshot::Snapshot,
) -> Vec<(String, usize, usize, usize)> {
    use std::collections::{HashMap, HashSet};

    let known_files: HashSet<&str> = snapshot.files.iter().map(|f| f.path.as_str()).collect();

    let mut in_degree: HashMap<String, usize> = HashMap::new();
    let mut out_degree: HashMap<String, usize> = HashMap::new();
    let mut loc_by_path: HashMap<String, usize> = HashMap::new();

    // Initialize all files with 0
    for file in &snapshot.files {
        in_degree.insert(file.path.clone(), 0);
        out_degree.insert(file.path.clone(), 0);
        loc_by_path.insert(file.path.clone(), file.loc);
    }

    // Count edges — deduped to distinct (from, to) importer pairs, and only
    // between edges whose endpoints are real snapshot files.
    let mut seen_pairs: HashSet<(&str, &str)> = HashSet::new();
    for edge in &snapshot.edges {
        if !known_files.contains(edge.from.as_str()) || !known_files.contains(edge.to.as_str()) {
            continue;
        }
        if !seen_pairs.insert((edge.from.as_str(), edge.to.as_str())) {
            continue;
        }
        *in_degree.entry(edge.to.clone()).or_insert(0) += 1;
        *out_degree.entry(edge.from.clone()).or_insert(0) += 1;
    }

    in_degree
        .into_iter()
        .map(|(path, in_deg)| {
            let out_deg = out_degree.get(&path).copied().unwrap_or(0);
            let loc = loc_by_path.get(&path).copied().unwrap_or(0);
            (path, in_deg, out_deg, loc)
        })
        .collect()
}

/// Handle the hotspots command - show static dependency degree bands
pub fn handle_hotspots_command(opts: &HotspotsOptions, global: &GlobalOptions) -> DispatchResult {
    use std::path::Path;

    // Show spinner unless in quiet/json mode
    let spinner = if !global.quiet && !global.json {
        Some(Spinner::new("Analyzing dependency hotspots..."))
    } else {
        None
    };

    // Load snapshot (auto-scan if missing)
    let root = opts.root.as_deref().unwrap_or(Path::new("."));

    let snapshot = match load_or_create_snapshot(root, global) {
        Ok(s) => s,
        Err(e) => {
            if let Some(s) = spinner {
                s.finish_error(&format!("Failed to load snapshot: {}", e));
            } else {
                eprintln!("[loct][error] {}", e);
            }
            return DispatchResult::Exit(1);
        }
    };

    // Build list of (path, in_degree, out_degree, loc)
    let mut hotspots = compute_hotspot_rows(&snapshot);

    // Filter
    let min_imports = opts.min_imports.unwrap_or(0);
    if opts.leaves_only {
        hotspots.retain(|(_, in_deg, _, _)| *in_deg == 0);
    } else if min_imports > 0 {
        hotspots.retain(|(_, in_deg, _, _)| *in_deg >= min_imports);
    }

    // Sort by in-degree (descending)
    hotspots.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    // Apply limit
    let limit = opts.limit.unwrap_or(50);
    if hotspots.len() > limit {
        hotspots.truncate(limit);
    }

    if let Some(s) = spinner {
        s.finish_success(&format!("Analyzed {} files", snapshot.files.len()));
    }

    // Output
    if global.json {
        let json_output: Vec<serde_json::Value> = hotspots
            .iter()
            .map(|(path, in_deg, out_deg, loc)| {
                let category = match *in_deg {
                    n if n >= 10 => "CORE",
                    n if n >= 3 => "SHARED",
                    n if n >= 1 => "PERIPHERAL",
                    _ => "LEAF",
                };
                serde_json::json!({
                    "path": path,
                    "in_degree": in_deg,
                    "out_degree": out_deg,
                    "loc": loc,
                    "category": category
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&json_output).unwrap_or_default()
        );
    } else {
        println!();
        println!(
            "Dependency Hotspots ({} files analyzed)",
            snapshot.files.len()
        );
        println!(
            "Static indexed graph: distinct known-file incoming/outgoing neighbors, all edge kinds."
        );
        println!(
            "Degree bands only. High degree suggests impact/follow inspection; low degree can include important entry points."
        );
        println!(
            "No runtime call counts, hot paths, performance scores, dead-code proof or refactoring safety certificate."
        );
        println!();

        // Group by category
        let core: Vec<_> = hotspots
            .iter()
            .filter(|(_, in_deg, _, _)| *in_deg >= 10)
            .collect();
        let shared: Vec<_> = hotspots
            .iter()
            .filter(|(_, in_deg, _, _)| *in_deg >= 3 && *in_deg < 10)
            .collect();
        let peripheral: Vec<_> = hotspots
            .iter()
            .filter(|(_, in_deg, _, _)| *in_deg >= 1 && *in_deg < 3)
            .collect();
        let leaves: Vec<_> = hotspots
            .iter()
            .filter(|(_, in_deg, _, _)| *in_deg == 0)
            .collect();

        if !core.is_empty() {
            println!("CORE (10+ incoming neighbors):");
            for (path, in_deg, out_deg, _loc) in &core {
                if opts.coupling {
                    println!("  [in:{:<3} out:{:<3}] {}", in_deg, out_deg, path);
                } else {
                    println!("  [{:>3}] {}", in_deg, path);
                }
            }
            println!();
        }

        if !shared.is_empty() {
            println!("SHARED (3-9 incoming neighbors):");
            for (path, in_deg, out_deg, _loc) in &shared {
                if opts.coupling {
                    println!("  [in:{:<3} out:{:<3}] {}", in_deg, out_deg, path);
                } else {
                    println!("  [{:>3}] {}", in_deg, path);
                }
            }
            println!();
        }

        if !peripheral.is_empty() {
            println!("PERIPHERAL (1-2 incoming neighbors):");
            for (path, in_deg, out_deg, _loc) in &peripheral {
                if opts.coupling {
                    println!("  [in:{:<3} out:{:<3}] {}", in_deg, out_deg, path);
                } else {
                    println!("  [{:>3}] {}", in_deg, path);
                }
            }
            println!();
        }

        if !leaves.is_empty() {
            println!("LEAF (0 incoming neighbors):");
            for (path, _, out_deg, _loc) in &leaves {
                if opts.coupling {
                    println!("  [in:0   out:{:<3}] {}", out_deg, path);
                } else {
                    println!("        {}", path);
                }
            }
            println!();
        }

        if hotspots.is_empty() {
            println!("  No files match the filter criteria.");
            println!();
        }

        // Summary
        println!(
            "Showing {} of {} files (--limit {})",
            hotspots.len(),
            snapshot.files.len(),
            limit
        );
        if opts.leaves_only {
            println!("Filtered to zero incoming degree (--leaves; overrides --min)");
        } else if min_imports > 0 {
            println!("Filtered to incoming degree >= {} (--min)", min_imports);
        }
    }

    DispatchResult::Exit(0)
}

/// Handle the layoutmap command - CSS z-index/sticky/grid analysis
pub fn handle_layoutmap_command(opts: &LayoutmapOptions, global: &GlobalOptions) -> DispatchResult {
    use crate::layoutmap::scan_css_layout;
    use std::path::Path;

    // Show spinner unless in quiet/json mode
    let spinner = if !global.quiet && !global.json {
        Some(Spinner::new("Analyzing CSS layout properties..."))
    } else {
        None
    };

    let root = opts.root.as_deref().unwrap_or(Path::new("."));

    // Scan CSS files
    let findings = match scan_css_layout(root, opts) {
        Ok(f) => f,
        Err(e) => {
            if let Some(s) = spinner {
                s.finish_error(&format!("Failed to scan CSS: {}", e));
            } else {
                eprintln!("[loct][error] {}", e);
            }
            return DispatchResult::Exit(1);
        }
    };

    if let Some(s) = spinner {
        s.finish_success(&format!("Found {} layout findings", findings.len()));
    }

    // Tailwind apps keep layout in utility classes, which this raw-CSS scan
    // does not read. Say so instead of reporting a misleading all-zero summary.
    let tailwind = crate::layoutmap::detect_tailwind(root);

    // Output
    if global.json {
        // stdout stays a bare findings array (wire contract); the scope
        // disclosure goes to stderr so scripts can still pipe stdout.
        println!(
            "{}",
            serde_json::to_string_pretty(&findings).unwrap_or_default()
        );
        if tailwind && !global.quiet {
            eprintln!(
                "[loct][layoutmap] {}",
                crate::layoutmap::TAILWIND_SCOPE_NOTE
            );
        }
    } else {
        print_layoutmap_human(&findings, opts, tailwind);
    }

    DispatchResult::Exit(0)
}

fn print_layoutmap_human(
    findings: &[crate::layoutmap::LayoutFinding],
    opts: &LayoutmapOptions,
    tailwind: bool,
) {
    use crate::layoutmap::{LayoutFinding, TAILWIND_SCOPE_NOTE};

    if findings.is_empty() {
        println!("\nNo CSS layout findings detected.");
        if tailwind {
            println!("{}", TAILWIND_SCOPE_NOTE);
        }
        println!();
        return;
    }

    // Group by type
    let zindex: Vec<_> = findings
        .iter()
        .filter(|f| matches!(f, LayoutFinding::ZIndex { .. }))
        .collect();
    let sticky: Vec<_> = findings
        .iter()
        .filter(|f| matches!(f, LayoutFinding::Sticky { .. }))
        .collect();
    let grid: Vec<_> = findings
        .iter()
        .filter(|f| matches!(f, LayoutFinding::Grid { .. }))
        .collect();
    let flex: Vec<_> = findings
        .iter()
        .filter(|f| matches!(f, LayoutFinding::Flex { .. }))
        .collect();

    println!();

    // Z-Index section
    if !opts.sticky_only && !opts.grid_only && !zindex.is_empty() {
        println!("Z-INDEX LAYERS (sorted by z-index):");
        let mut zindex_sorted: Vec<_> = zindex.iter().collect();
        zindex_sorted.sort_by(|a, b| {
            let za = match a {
                LayoutFinding::ZIndex { z_index, .. } => *z_index,
                _ => 0,
            };
            let zb = match b {
                LayoutFinding::ZIndex { z_index, .. } => *z_index,
                _ => 0,
            };
            zb.cmp(&za)
        });

        for finding in zindex_sorted {
            if let LayoutFinding::ZIndex {
                file,
                line,
                selector,
                z_index,
            } = finding
            {
                println!(
                    "  z-index: {:>6}  {}  ({}:{})",
                    z_index, selector, file, line
                );
            }
        }
        println!();
    }

    // Sticky section
    if !opts.zindex_only && !opts.grid_only && !sticky.is_empty() {
        println!("STICKY/FIXED ELEMENTS:");
        for finding in &sticky {
            if let LayoutFinding::Sticky {
                file,
                line,
                selector,
                position,
            } = finding
            {
                println!("  {} {:>6}  ({}:{})", selector, position, file, line);
            }
        }
        println!();
    }

    // Grid section
    if !opts.zindex_only && !opts.sticky_only && !grid.is_empty() {
        println!("CSS GRID CONTAINERS:");
        for finding in &grid {
            if let LayoutFinding::Grid {
                file,
                line,
                selector,
            } = finding
            {
                println!("  {}  ({}:{})", selector, file, line);
            }
        }
        println!();
    }

    // Flex section (only if not filtering)
    if !opts.zindex_only && !opts.sticky_only && !opts.grid_only && !flex.is_empty() {
        println!("FLEX CONTAINERS:");
        for finding in &flex {
            if let LayoutFinding::Flex {
                file,
                line,
                selector,
            } = finding
            {
                println!("  {}  ({}:{})", selector, file, line);
            }
        }
        println!();
    }

    // Summary
    println!(
        "Total: {} z-index, {} sticky/fixed, {} grid, {} flex",
        zindex.len(),
        sticky.len(),
        grid.len(),
        flex.len()
    );
    if tailwind {
        println!("{}", TAILWIND_SCOPE_NOTE);
    }
}
/// Handle the zombie command - find all zombie code
pub fn handle_zombie_command(opts: &ZombieOptions, global: &GlobalOptions) -> DispatchResult {
    use crate::analyzer::dead_parrots::DeadFilterConfig;
    use crate::analyzer::health_inputs::canonical_exact_twins_with_sources;
    use crate::analyzer::twins::build_symbol_registry;
    use std::collections::HashMap;
    use std::path::Path;

    // Deprecation warning (goes to stderr, won't break piped output)
    warn_deprecated("zombie", "loct '.dead_parrots' --artifact findings");

    // Show spinner unless in quiet/json mode
    let spinner = if !global.quiet && !global.json {
        Some(Spinner::new("Hunting for zombie code..."))
    } else {
        None
    };

    // Load snapshot (auto-scan if missing)
    let root = opts
        .roots
        .first()
        .map(|p| p.as_path())
        .unwrap_or(Path::new("."));

    let snapshot = match load_or_create_snapshot(root, global) {
        Ok(s) => s,
        Err(e) => {
            if let Some(s) = spinner {
                s.finish_error(&format!("Failed to load snapshot: {}", e));
            } else {
                eprintln!("[loct][error] {}", e);
            }
            return DispatchResult::Exit(1);
        }
    };

    // 1. Find dead exports
    let dead_ok_globs = crate::fs_utils::load_loctignore_dead_ok_globs(root);
    let dead_exports = crate::analyzer::dead_parrots::compute_dead_truth_with(
        &snapshot,
        DeadFilterConfig {
            include_tests: opts.include_tests,
            include_helpers: false,
            library_mode: global.library_mode,
            example_globs: Vec::new(),
            python_library_mode: global.python_library,
            include_ambient: false,
            include_dynamic: false,
            workspace_closed: false,
            dead_ok_globs,
        },
        false,
    )
    .dead;

    // 2. Find orphan files (files with 0 importers)
    let mut in_degree: HashMap<String, usize> = HashMap::new();

    // Initialize all files with 0
    for file in &snapshot.files {
        in_degree.insert(file.path.clone(), 0);
    }

    // Count edges
    for edge in &snapshot.edges {
        *in_degree.entry(edge.to.clone()).or_insert(0) += 1;
    }

    // Filter to orphan files (0 importers, non-entry-points, non-tests unless requested)
    let mut orphan_files: Vec<(String, usize)> = in_degree
        .iter()
        .filter(|(path, count)| {
            if **count > 0 {
                return false;
            }
            // Skip entry points
            if is_entry_point(path.as_str()) {
                return false;
            }
            // Skip tests unless --include-tests
            opts.include_tests || !is_test_file_path(path.as_str())
        })
        .map(|(path, _)| {
            let loc = snapshot
                .files
                .iter()
                .find(|f| &f.path == path)
                .map(|f| f.loc)
                .unwrap_or(0);
            (path.clone(), loc)
        })
        .collect();

    // Sort by LOC descending (biggest files first - most impact)
    orphan_files.sort_by_key(|b| std::cmp::Reverse(b.1));

    // 3. Find shadow exports (same symbol exported by multiple files where some have 0 imports)
    let twins = canonical_exact_twins_with_sources(
        &snapshot.files,
        snapshot.semantic_facts.as_ref(),
        opts.include_tests,
        &mut crate::analyzer::twins::TwinSources::for_request(&snapshot, root),
    );
    let registry = build_symbol_registry(&snapshot.files, opts.include_tests);

    // Shadow exports: twins where at least one location is dead but not all
    let shadow_exports = crate::analyzer::twins::collect_shadow_exports(
        &snapshot.files,
        &twins,
        &registry,
        Some(root),
    );

    // Calculate total LOC for orphan files
    let orphan_loc: usize = orphan_files.iter().map(|(_, loc)| loc).sum();

    if let Some(s) = spinner {
        s.finish_success(&format!(
            "Found {} dead exports, {} orphan files, {} shadow exports",
            dead_exports.len(),
            orphan_files.len(),
            shadow_exports.len()
        ));
    }

    // Output results
    if global.json {
        let json = serde_json::json!({
            "dead_exports": dead_exports.iter().map(|d| {
                serde_json::json!({
                    "file": d.file,
                    "line": d.line,
                    "symbol": d.symbol,
                    "confidence": d.confidence
                })
            }).collect::<Vec<_>>(),
            "orphan_files": orphan_files.iter().map(|(path, loc)| {
                serde_json::json!({
                    "path": path,
                    "loc": loc
                })
            }).collect::<Vec<_>>(),
            "shadow_exports": shadow_exports.iter().map(|(symbol, total, dead)| {
                serde_json::json!({
                    "symbol": symbol,
                    "total_locations": total,
                    "dead_locations": dead
                })
            }).collect::<Vec<_>>(),
            "summary": {
                "dead_exports_count": dead_exports.len(),
                "orphan_files_count": orphan_files.len(),
                "orphan_files_loc": orphan_loc,
                "shadow_exports_count": shadow_exports.len(),
                "total_zombie_items": dead_exports.len() + orphan_files.len() + shadow_exports.len()
            }
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&json).unwrap_or_default()
        );
    } else {
        // Human-readable output
        println!();
        println!("=== Zombie Code Report ===");
        println!();

        // Dead Exports section
        println!("Dead Exports ({}):", dead_exports.len());
        if dead_exports.is_empty() {
            println!("  (none)");
        } else {
            for (i, dead) in dead_exports.iter().take(10).enumerate() {
                let line_str = dead
                    .line
                    .map(|l| l.to_string())
                    .unwrap_or_else(|| "?".to_string());
                println!(
                    "  {}:{}  {} [{}]",
                    dead.file, line_str, dead.symbol, dead.confidence
                );
                if i == 9 && dead_exports.len() > 10 {
                    println!("  ... and {} more", dead_exports.len() - 10);
                }
            }
        }
        println!();

        // Orphan Files section
        println!(
            "Orphan Files (0 importers, {} files, {} LOC):",
            orphan_files.len(),
            orphan_loc
        );
        if orphan_files.is_empty() {
            println!("  (none)");
        } else {
            for (i, (path, loc)) in orphan_files.iter().take(10).enumerate() {
                println!("  {} ({} LOC)", path, loc);
                if i == 9 && orphan_files.len() > 10 {
                    println!("  ... and {} more", orphan_files.len() - 10);
                }
            }
        }
        println!();

        // Shadow Exports section
        println!("Shadow Exports ({}):", shadow_exports.len());
        if shadow_exports.is_empty() {
            println!("  (none)");
        } else {
            for (symbol, total, dead) in &shadow_exports {
                println!("  {} exported by {} files, {} dead", symbol, total, dead);
            }
        }
        println!();

        // Summary
        let total_items = dead_exports.len() + orphan_files.len() + shadow_exports.len();
        println!(
            "Total: {} zombie items, ~{} LOC to review",
            total_items, orphan_loc
        );
        println!();
    }

    DispatchResult::Exit(0)
}

/// Check if a file is an entry point
fn is_entry_point(path: &str) -> bool {
    path.ends_with("/main.rs")
        || path.ends_with("/lib.rs")
        || path.ends_with("/main.ts")
        || path.ends_with("/main.tsx")
        || path.ends_with("/main.js")
        || path.ends_with("/main.jsx")
        || path.ends_with("/index.ts")
        || path.ends_with("/index.tsx")
        || path.ends_with("/index.js")
        || path.ends_with("/index.jsx")
        || path.ends_with("/App.tsx")
        || path.ends_with("/App.jsx")
        || path.ends_with("/_app.tsx")
        || path.ends_with("/_app.jsx")
        || path.ends_with("/__init__.py")
        || path == "main.rs"
        || path == "lib.rs"
        || path == "main.ts"
        || path == "index.ts"
}

/// Handle the health command - quick summary of cycles + dead + twins
pub fn handle_health_command(opts: &HealthOptions, global: &GlobalOptions) -> DispatchResult {
    use crate::analyzer::cycles::{CycleCompilability, find_cycles_classified_with_lazy};
    use crate::analyzer::dead_parrots::DeadFilterConfig;
    use crate::analyzer::health_inputs::canonical_exact_twins_with_sources;
    use crate::colors::Painter;
    use std::collections::{HashMap, HashSet};
    use std::path::Path;

    let p = Painter::new(global.color);

    // Show spinner unless in quiet/json mode
    let spinner = if !global.quiet && !global.json {
        Some(Spinner::new("Running health check..."))
    } else {
        None
    };

    // Load snapshot (auto-scan if missing)
    let root = opts
        .roots
        .first()
        .map(|p| p.as_path())
        .unwrap_or(Path::new("."));

    let snapshot = match load_or_create_snapshot(root, global) {
        Ok(s) => s,
        Err(e) => {
            if let Some(s) = spinner {
                s.finish_error(&format!("Failed to load snapshot: {}", e));
            } else {
                eprintln!("[loct][error] {}", e);
            }
            return DispatchResult::Exit(1);
        }
    };

    // 1. Cycles analysis
    let edges: Vec<(String, String, String)> = snapshot
        .edges
        .iter()
        .map(|e| (e.from.clone(), e.to.clone(), e.label.clone()))
        .collect();

    let (mut classified_cycles, _) = find_cycles_classified_with_lazy(&edges);
    let view = crate::suppressions::ReviewedView::for_snapshot(&snapshot);
    classified_cycles.retain(|cycle| !view.cycle_suppressed(&cycle.nodes));

    let high_risk_cycles = classified_cycles
        .iter()
        .filter(|c| c.compilability == CycleCompilability::Breaking)
        .count();
    let structural_cycles = classified_cycles
        .iter()
        .filter(|c| c.compilability == CycleCompilability::Structural)
        .count();
    let total_cycles = classified_cycles.len();

    // 2. Dead exports analysis
    let dead_ok_globs = crate::fs_utils::load_loctignore_dead_ok_globs(root);
    let dead_exports = crate::analyzer::dead_parrots::compute_dead_truth_with(
        &snapshot,
        DeadFilterConfig {
            include_tests: opts.include_tests,
            include_helpers: false,
            library_mode: global.library_mode,
            example_globs: Vec::new(),
            python_library_mode: global.python_library,
            include_ambient: false,
            include_dynamic: false,
            workspace_closed: false,
            dead_ok_globs,
        },
        false,
    )
    .dead;

    // Count by confidence
    let high_confidence = dead_exports
        .iter()
        .filter(|d| d.confidence == "high")
        .count();
    let low_confidence = dead_exports.len() - high_confidence;
    let mut dead_by_file: HashMap<String, usize> = HashMap::new();
    for dead in &dead_exports {
        *dead_by_file.entry(dead.file.clone()).or_insert(0) += 1;
    }
    let mut top_dead_files: Vec<(String, usize)> = dead_by_file.into_iter().collect();
    top_dead_files.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let top_dead_files: Vec<String> = top_dead_files
        .into_iter()
        .take(3)
        .map(|(path, count)| {
            let display_name = Path::new(&path)
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or(path.as_str());
            format!("{display_name} ({count} dead)")
        })
        .collect();

    // 3. Twins analysis
    let twins = canonical_exact_twins_with_sources(
        &snapshot.files,
        snapshot.semantic_facts.as_ref(),
        opts.include_tests,
        &mut crate::analyzer::twins::TwinSources::for_request(&snapshot, root),
    );
    let twin_count = twins.len();
    let mut twin_examples: Vec<(String, usize)> = twins
        .iter()
        .map(|twin| {
            let file_count = twin
                .locations
                .iter()
                .map(|loc| loc.file_path.as_str())
                .collect::<HashSet<_>>()
                .len();
            (twin.name.clone(), file_count)
        })
        .collect();
    twin_examples.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let top_twin_groups: Vec<String> = twin_examples
        .into_iter()
        .take(3)
        .map(|(name, file_count)| format!("{name} ({file_count} files)"))
        .collect();

    if let Some(s) = spinner {
        s.finish_success("Health check complete");
    }

    // Output results
    if global.json {
        // private contributor feedback hak 2026-05-18 Screenscribe #1: `loct health` must
        // not return silent `OK` while `loct findings`, `loct insights`,
        // and broad `loct twins` (barrel chaos + missing index.ts +
        // inconsistent paths) report real issues in the same snapshot.
        // JSON consumers get an explicit `scope` block enumerating what
        // is and is not measured by this command.
        let json = serde_json::json!({
            "cycles": {
                "total": total_cycles,
                "high_risk": high_risk_cycles,
                "structural": structural_cycles
            },
            "dead_exports": {
                "total": dead_exports.len(),
                "high_confidence": high_confidence,
                "low_confidence": low_confidence
            },
            "twins": {
                "total": twin_count
            },
            "scope": {
                "covered": ["cycles", "dead_exports", "exact_twin_groups"],
                "not_covered": [
                    "duplicate_export_groups (see `loct findings`)",
                    "insights / huge files / missing handlers (see `loct insights`)",
                    "barrel chaos / missing index.ts / inconsistent paths (see `loct twins`)",
                    "coverage gaps (see `loct coverage`)",
                    "route twins (see `loct routes`)"
                ],
                "doctrine_note": "narrow OK on this surface does not imply broad OK across the repo"
            }
        });
        println!("{}", serde_json::to_string_pretty(&json).unwrap());
    } else {
        println!("\n{}\n", p.header("Health Check Summary"));

        // Cycles
        if total_cycles == 0 {
            println!("Cycles:      {} (none detected)", p.ok("[OK]"));
        } else {
            let status = if high_risk_cycles > 0 {
                p.error(&format!("{} total", total_cycles))
            } else {
                p.warn(&format!("{} total", total_cycles))
            };
            println!(
                "Cycles:      {} ({} high-risk, {} structural)",
                status,
                p.error(&high_risk_cycles.to_string()),
                p.warn(&structural_cycles.to_string())
            );
        }

        // Dead exports
        if dead_exports.is_empty() {
            println!("Dead:        {} (none detected)", p.ok("[OK]"));
        } else {
            println!(
                "Dead:        {} high confidence, {} low",
                p.ok(&high_confidence.to_string()),
                p.warn(&low_confidence.to_string())
            );
            if !top_dead_files.is_empty() {
                println!("             top files: {}", top_dead_files.join(", "));
            }
        }

        // Twins
        if twin_count == 0 {
            println!("Twins:       {} (none detected)", p.ok("[OK]"));
        } else {
            println!(
                "Twins:       {} duplicate symbol groups",
                p.warn(&twin_count.to_string())
            );
            if !top_twin_groups.is_empty() {
                println!("             top: {}", top_twin_groups.join(", "));
            }
        }

        println!();
        // private contributor feedback hak 2026-05-18 Screenscribe #1: `health` must
        // tell the operator what it did NOT check, so a green narrow-OK
        // never reads as a green broad-OK. Footer enumerates the broader
        // surfaces explicitly.
        println!(
            "{}",
            p.dim("Scope: this summary measures cycles, dead exports, and exact-twin groups only.")
        );
        println!(
            "{}",
            p.dim("Not covered here: duplicate exports, insights, barrel chaos, coverage gaps, route twins.")
        );
        println!(
            "Run {}, {}, {}, {}, {} for the broader surface.",
            p.dim("`loct findings`"),
            p.dim("`loct insights`"),
            p.dim("`loct twins`"),
            p.dim("`loct coverage`"),
            p.dim("`loct routes`")
        );
        println!(
            "Drill into this summary with {}, {}, {}.",
            p.dim("`loct cycles`"),
            p.dim("`loct dead`"),
            p.dim("`loct twins`")
        );
        println!();
    }

    DispatchResult::Exit(0)
}

fn build_audit_json(
    findings: &crate::analyzer::audit_report::AuditFindings,
    limit: Option<usize>,
) -> serde_json::Value {
    crate::analysis_reports::audit_json_report(findings, limit)
}

/// Handle the audit command - full codebase audit with actionable markdown report
pub fn handle_audit_command(opts: &AuditOptions, global: &GlobalOptions) -> DispatchResult {
    use crate::analyzer::audit_report::{generate_markdown_report, generate_todos};
    use crate::analyzer::cycles::CycleCompilability;
    use std::path::Path;

    // Show spinner unless in quiet/json mode
    let spinner = if !global.quiet && !global.json {
        Some(Spinner::new("Running full audit..."))
    } else {
        None
    };

    // Load snapshot (auto-scan if missing)
    let root = opts
        .roots
        .first()
        .map(|p| p.as_path())
        .unwrap_or(Path::new("."));

    let snapshot = match load_or_create_snapshot(root, global) {
        Ok(s) => s,
        Err(e) => {
            if let Some(s) = spinner {
                s.finish_error(&format!("Failed to load snapshot: {}", e));
            } else {
                eprintln!("[loct][error] {}", e);
            }
            return DispatchResult::Exit(1);
        }
    };

    // One source of truth: the same audit_findings() the library JSON uses.
    // Role/artifact/entrypoint fences live there — do not reimplement them here.
    let findings = crate::analysis_reports::audit_findings(
        &snapshot,
        root,
        crate::analysis_reports::AuditReportOptions {
            include_tests: opts.include_tests,
            library_mode: global.library_mode,
            python_library: global.python_library,
        },
    );

    if let Some(s) = spinner {
        s.finish_success("Audit complete");
    }

    // Calculate summary stats for terminal output
    use crate::colors::Painter;
    let p = Painter::new(global.color);

    let (high_confidence, _low_confidence) =
        crate::analyzer::audit_report::dead_confidence_split(&findings);
    let high_risk_cycles = findings
        .cycles
        .iter()
        .filter(|c| c.compilability == CycleCompilability::Breaking)
        .count();

    // Output results
    if global.json {
        let json = build_audit_json(&findings, opts.limit);
        println!("{}", serde_json::to_string_pretty(&json).unwrap());
    } else {
        // Audit markdown is artifact-only to avoid truncation in terminal/agent pipelines.
        let loctree_dir = crate::snapshot::Snapshot::artifacts_dir(root);
        if !loctree_dir.exists() {
            std::fs::create_dir_all(&loctree_dir).ok();
        }

        let (filename, output) = if opts.todos {
            ("audit_todos.md", generate_todos(&findings, opts.limit))
        } else {
            (
                "audit_report.md",
                generate_markdown_report(&findings, opts.limit),
            )
        };

        let report_path = loctree_dir.join(filename);

        // Write report to file
        if let Err(e) = std::fs::write(&report_path, &output) {
            eprintln!("{}", p.error(&format!("Failed to write report: {}", e)));
            return DispatchResult::Exit(1);
        }

        // Print colored summary to terminal. Counts come from the same
        // `audit_breakdown` the markdown report quotes, so the two cannot drift.
        let breakdown = crate::analyzer::audit_report::audit_breakdown(&findings);
        let scored_twins = breakdown.twins;
        let name_collisions = breakdown.name_collisions;
        let total_issues = breakdown.actionable();

        println!("\n{}\n", p.header("Audit Summary"));
        let health = crate::analyzer::audit_report::audit_health(&findings);
        println!(
            "  Files: {}  |  LOC: {}  |  Actionable: {}  |  Health: {}",
            p.number(findings.total_files),
            p.number(findings.total_loc),
            if total_issues > 0 {
                p.warn(&total_issues.to_string())
            } else {
                p.ok(&total_issues.to_string())
            },
            health.format_score()
        );

        if high_risk_cycles > 0 {
            println!(
                "  {} {} breaking cycles",
                p.error("[!]"),
                p.error(&high_risk_cycles.to_string())
            );
        }
        // Both confidence tiers, always: a low-confidence tail hidden behind a
        // "high only" count is what made `audit` and `findings` look contradictory.
        if !findings.dead_exports.is_empty() {
            let tag = if high_confidence > 0 {
                p.warn("[~]")
            } else {
                p.dim("[~]")
            };
            println!(
                "  {} {}",
                tag,
                crate::analyzer::audit_report::dead_exports_line(&findings)
            );
        }
        if scored_twins > 0 {
            println!(
                "  {} {} shape-similar twin groups",
                p.info("[i]"),
                p.info(&scored_twins.to_string())
            );
        }
        if name_collisions > 0 {
            println!(
                "  {} {} name collisions (not scored)",
                p.dim("[i]"),
                p.dim(&name_collisions.to_string())
            );
        }

        println!(
            "  {}",
            p.dim(&crate::analyzer::audit_report::health_scope_line())
        );
        println!("  Actionable: {}", breakdown.describe());

        println!(
            "\n{} {}\n",
            p.ok("Report saved:"),
            p.path(&report_path.display().to_string())
        );

        // Open the file (unless --no-open)
        if !opts.no_open {
            #[cfg(target_os = "macos")]
            {
                std::process::Command::new("open")
                    .arg(&report_path)
                    .spawn()
                    .ok();
            }
            #[cfg(target_os = "linux")]
            {
                std::process::Command::new("xdg-open")
                    .arg(&report_path)
                    .spawn()
                    .ok();
            }
            #[cfg(target_os = "windows")]
            {
                std::process::Command::new("cmd")
                    .args(["/C", "start", &report_path.display().to_string()])
                    .spawn()
                    .ok();
            }
        }
    }

    DispatchResult::Exit(0)
}

/// Handle the doctor command - interactive diagnostics with actionable recommendations
pub fn handle_doctor_command(opts: &DoctorOptions, global: &GlobalOptions) -> DispatchResult {
    use crate::analyzer::cycles::{CycleCompilability, find_cycles_classified_with_lazy};
    use crate::analyzer::dead_parrots::DeadFilterConfig;
    use crate::analyzer::health_inputs::canonical_exact_twins_with_sources;
    use crate::colors::Painter;
    use std::path::Path;

    let p = Painter::new(global.color);

    let spinner = if !global.quiet && !global.json {
        Some(Spinner::new("Running diagnostics..."))
    } else {
        None
    };

    let root = opts
        .roots
        .first()
        .map(|p| p.as_path())
        .unwrap_or(Path::new("."));

    let snapshot = match load_or_create_snapshot(root, global) {
        Ok(s) => s,
        Err(e) => {
            if let Some(s) = spinner {
                s.finish_error(&format!("Failed to load snapshot: {}", e));
            } else {
                eprintln!("[loct][error] {}", e);
            }
            return DispatchResult::Exit(1);
        }
    };

    // 1. Cycles analysis
    let edges: Vec<(String, String, String)> = snapshot
        .edges
        .iter()
        .map(|e| (e.from.clone(), e.to.clone(), e.label.clone()))
        .collect();

    let (mut classified_cycles, _) = find_cycles_classified_with_lazy(&edges);
    let view = crate::suppressions::ReviewedView::for_snapshot(&snapshot);
    classified_cycles.retain(|cycle| !view.cycle_suppressed(&cycle.nodes));

    let high_risk_cycles: Vec<_> = classified_cycles
        .iter()
        .filter(|c| c.compilability == CycleCompilability::Breaking)
        .collect();
    let structural_cycles: Vec<_> = classified_cycles
        .iter()
        .filter(|c| c.compilability == CycleCompilability::Structural)
        .collect();

    // 2. Dead exports analysis
    let dead_ok_globs = crate::fs_utils::load_loctignore_dead_ok_globs(root);
    let dead_exports = crate::analyzer::dead_parrots::compute_dead_truth_with(
        &snapshot,
        DeadFilterConfig {
            include_tests: opts.include_tests,
            include_helpers: false,
            library_mode: global.library_mode,
            example_globs: Vec::new(),
            python_library_mode: global.python_library,
            include_ambient: false,
            include_dynamic: false,
            workspace_closed: false,
            dead_ok_globs,
        },
        false,
    )
    .dead;

    let high_confidence_dead: Vec<_> = dead_exports
        .iter()
        .filter(|d| d.confidence == "high")
        .collect();
    let low_confidence_dead: Vec<_> = dead_exports
        .iter()
        .filter(|d| d.confidence != "high")
        .collect();

    // 3. Twins analysis
    let twins = canonical_exact_twins_with_sources(
        &snapshot.files,
        snapshot.semantic_facts.as_ref(),
        opts.include_tests,
        &mut crate::analyzer::twins::TwinSources::for_request(&snapshot, root),
    );

    // 4. Categorize findings
    let mut auto_fixable = high_confidence_dead.len();
    let mut needs_review = low_confidence_dead.len() + high_risk_cycles.len();
    let mut false_positive_patterns: Vec<String> = Vec::new();

    for twin in &twins {
        let has_index = twin
            .locations
            .iter()
            .any(|loc| loc.file_path.contains("index."));
        let has_test = twin
            .locations
            .iter()
            .any(|loc| loc.file_path.contains("test") || loc.file_path.contains("spec"));
        if has_index || has_test {
            let pattern = if has_index {
                "**/index.*".to_string()
            } else {
                "**/*test*".to_string()
            };
            if !false_positive_patterns.contains(&pattern) {
                false_positive_patterns.push(pattern);
            }
            needs_review += 1;
        } else {
            auto_fixable += 1;
        }
    }

    if let Some(s) = spinner {
        s.finish_success("Diagnostics complete");
    }

    if global.json {
        let json = serde_json::json!({
            "summary": {
                "auto_fixable": auto_fixable,
                "needs_review": needs_review,
                "total_issues": auto_fixable + needs_review
            },
            "cycles": {
                "high_risk": high_risk_cycles.len(),
                "structural": structural_cycles.len(),
                "total": classified_cycles.len()
            },
            "dead_exports": {
                "high_confidence": high_confidence_dead.len(),
                "low_confidence": low_confidence_dead.len(),
                "total": dead_exports.len()
            },
            "twins": { "total": twins.len() },
            "suggested_suppressions": false_positive_patterns
        });
        println!("{}", serde_json::to_string_pretty(&json).unwrap());
    } else {
        println!("\n{}\n", p.header("=== Doctor Diagnostics ==="));
        println!(
            "Found {} issues: {} auto-fixable, {} need review\n",
            p.number(auto_fixable + needs_review),
            p.ok(&auto_fixable.to_string()),
            p.warn(&needs_review.to_string())
        );

        // Cycles
        if !classified_cycles.is_empty() {
            println!(
                "{} ({} total):",
                p.header("Circular Imports"),
                p.number(classified_cycles.len())
            );
            if !high_risk_cycles.is_empty() {
                println!(
                    "  {} {} (breaking)",
                    p.error(&high_risk_cycles.len().to_string()),
                    p.error("high-risk cycles")
                );
                for (i, cycle) in high_risk_cycles.iter().take(3).enumerate() {
                    println!(
                        "    {}. {} -> {} files",
                        i + 1,
                        p.path(&cycle.nodes[0]),
                        cycle.nodes.len()
                    );
                }
                if high_risk_cycles.len() > 3 {
                    println!(
                        "    {} {} more",
                        p.dim("...and"),
                        high_risk_cycles.len() - 3
                    );
                }
            }
            if !structural_cycles.is_empty() {
                println!(
                    "  {} {} (warnings)",
                    p.warn(&structural_cycles.len().to_string()),
                    p.warn("structural cycles")
                );
            }
            println!("  Run {} for details\n", p.dim("`loct cycles`"));
        }

        // Dead exports
        if !dead_exports.is_empty() {
            println!(
                "{} ({} total):",
                p.header("Dead Exports"),
                p.number(dead_exports.len())
            );
            println!(
                "  {} {} (safe to remove)",
                p.ok(&high_confidence_dead.len().to_string()),
                p.ok("high confidence")
            );
            for (i, dead) in high_confidence_dead.iter().take(5).enumerate() {
                let line_str = dead
                    .line
                    .map(|l| l.to_string())
                    .unwrap_or_else(|| "?".to_string());
                println!(
                    "    {}. {}:{} - {}",
                    i + 1,
                    p.path(&dead.file),
                    line_str,
                    p.symbol(&dead.symbol)
                );
            }
            if high_confidence_dead.len() > 5 {
                println!(
                    "    {} {} more",
                    p.dim("...and"),
                    high_confidence_dead.len() - 5
                );
            }
            if !low_confidence_dead.is_empty() {
                println!(
                    "  {} {} (needs review)",
                    p.warn(&low_confidence_dead.len().to_string()),
                    p.warn("low confidence")
                );
            }
            println!("  Run {} for full list\n", p.dim("`loct dead`"));
        }

        // Twins
        if !twins.is_empty() {
            println!(
                "{} ({} groups):",
                p.header("Duplicate Symbols"),
                p.number(twins.len())
            );
            for (i, twin) in twins.iter().take(3).enumerate() {
                println!(
                    "    {}. {} appears in {} files",
                    i + 1,
                    p.symbol(&format!("'{}'", twin.name)),
                    p.number(twin.locations.len())
                );
            }
            if twins.len() > 3 {
                println!("    {} {} more groups", p.dim("...and"), twins.len() - 3);
            }
            println!("  Run {} for details\n", p.dim("`loct twins`"));
        }

        // Suppressions
        if !false_positive_patterns.is_empty() {
            println!(
                "{} for false positives:",
                p.header("Suggested .loctignore entries")
            );
            for pattern in &false_positive_patterns {
                println!("  {}", p.path(pattern));
            }

            if opts.apply_suppressions {
                println!("\n{}...", p.info("Applying suppressions to .loctignore"));
                let loctignore_path = root.join(".loctignore");
                if let Ok(mut file) = std::fs::OpenOptions::new()
                    .append(true)
                    .create(true)
                    .open(&loctignore_path)
                {
                    use std::io::Write;
                    writeln!(file, "\n# Auto-generated by loct doctor").ok();
                    for pattern in &false_positive_patterns {
                        writeln!(file, "{}", pattern).ok();
                    }
                    println!(
                        "{} {}",
                        p.ok("Suppressions written to"),
                        p.path(&loctignore_path.display().to_string())
                    );
                } else {
                    eprintln!("{}", p.error("Failed to write .loctignore"));
                }
            } else {
                println!(
                    "\nRun with {} to automatically add these",
                    p.info("--apply-suppressions")
                );
            }
            println!();
        }

        // Next steps
        println!("{}:", p.header("Next steps"));
        if auto_fixable > 0 {
            println!(
                "  1. Review {} dead exports and remove if safe",
                p.ok("high-confidence")
            );
            println!("  2. Run tests after each removal to ensure nothing breaks");
        }
        if needs_review > 0 {
            println!(
                "  3. Investigate {} findings manually",
                p.warn("low-confidence")
            );
        }
        if !high_risk_cycles.is_empty() {
            println!(
                "  4. Break {} using dependency injection or interfaces",
                p.error("circular imports")
            );
        }
        println!();
    }

    DispatchResult::Exit(0)
}

/// Handle the plan command - generate refactoring plan
pub fn handle_plan_command(opts: &PlanOptions, global: &GlobalOptions) -> DispatchResult {
    use crate::refactor_plan::{generate_refactor_plan, output, parse_target_layout_spec};
    use crate::snapshot::resolve_snapshot_root;
    use std::path::PathBuf;

    // Show spinner unless in quiet/json mode
    let spinner = if !global.quiet && !global.json {
        Some(Spinner::new("Generating refactor plan..."))
    } else {
        None
    };

    let roots: Vec<PathBuf> = if opts.roots.is_empty() {
        vec![PathBuf::from(".")]
    } else {
        opts.roots.clone()
    };

    let snapshot_root = resolve_snapshot_root(&roots);
    let snapshot = match load_or_create_snapshot(&snapshot_root, global) {
        Ok(s) => s,
        Err(e) => {
            if let Some(s) = spinner {
                s.finish_error(&format!("Failed to load snapshot: {}", e));
            } else {
                eprintln!("[loct][error] {}", e);
            }
            return DispatchResult::Exit(1);
        }
    };

    let layout = match opts.target_layout.as_deref() {
        Some(spec) => match parse_target_layout_spec(spec) {
            Ok(map) => Some(map),
            Err(e) => {
                if let Some(s) = spinner {
                    s.finish_error(&e);
                } else {
                    eprintln!("[loct][error] {}", e);
                }
                return DispatchResult::Exit(2);
            }
        },
        None => None,
    };

    // Generate one plan per root (multi-target output)
    let mut plans = Vec::new();
    let mut skipped = Vec::new();
    for root in &roots {
        let target_dir = root.as_path();
        let target_str = target_dir.to_str().unwrap_or(".");
        match generate_refactor_plan(&snapshot, target_str, layout.as_ref()) {
            Some(plan) => plans.push(plan),
            None => skipped.push(target_str.to_string()),
        }
    }

    if plans.is_empty() {
        if let Some(s) = spinner {
            s.finish_success("No files need reorganization");
        } else if !global.quiet {
            if skipped.len() == 1 {
                println!("No files need reorganization in {}", skipped[0]);
            } else {
                println!("No files need reorganization in any target");
            }
        }
        return DispatchResult::Exit(0);
    }

    if let Some(s) = spinner {
        let total_moves: usize = plans.iter().map(|p| p.stats.files_to_move).sum();
        let total_shims: usize = plans.iter().map(|p| p.stats.shims_needed).sum();
        s.finish_success(&format!(
            "Generated plan(s): {} target(s), {} moves, {} shims",
            plans.len(),
            total_moves,
            total_shims
        ));
    }

    // Handle output based on flags
    if opts.all {
        // Generate all formats
        let base_path = opts
            .output
            .clone()
            .unwrap_or_else(|| std::path::PathBuf::from("refactor-plan"));

        let md_path = base_path.with_extension("md");
        let json_path = base_path.with_extension("json");
        let script_path = base_path.with_extension("sh");

        if plans.len() == 1 {
            if let Err(e) = output::output_as_markdown(&plans[0], &md_path) {
                eprintln!("[loct][error] Failed to write markdown: {}", e);
                return DispatchResult::Exit(1);
            }
        } else if let Err(e) = output::output_bundle_as_markdown(&plans, &md_path) {
            eprintln!("[loct][error] Failed to write markdown: {}", e);
            return DispatchResult::Exit(1);
        }

        if plans.len() == 1 {
            if let Err(e) = output::output_as_json(&plans[0], &json_path) {
                eprintln!("[loct][error] Failed to write JSON: {}", e);
                return DispatchResult::Exit(1);
            }
        } else if let Err(e) = output::output_bundle_as_json(&plans, &json_path) {
            eprintln!("[loct][error] Failed to write JSON: {}", e);
            return DispatchResult::Exit(1);
        }

        if plans.len() == 1 {
            if let Err(e) = output::output_as_script(&plans[0], &script_path) {
                eprintln!("[loct][error] Failed to write script: {}", e);
                return DispatchResult::Exit(1);
            }
        } else if let Err(e) = output::output_bundle_as_script(&plans, &script_path) {
            eprintln!("[loct][error] Failed to write script: {}", e);
            return DispatchResult::Exit(1);
        }

        if !global.quiet {
            println!("Generated:");
            println!("  {} (markdown)", md_path.display());
            println!("  {} (json)", json_path.display());
            println!("  {} (script)", script_path.display());
        }

        // Auto-open markdown if not suppressed
        if !opts.no_open {
            #[cfg(target_os = "macos")]
            {
                let _ = std::process::Command::new("open").arg(&md_path).spawn();
            }
        }
    } else if opts.json || global.json {
        // Output JSON to stdout
        if plans.len() == 1 {
            println!("{}", output::format_as_json(&plans[0]));
        } else {
            println!("{}", output::format_bundle_as_json(&plans));
        }
    } else if opts.script {
        // Output script to stdout (or file)
        if let Some(ref path) = opts.output {
            let result = if plans.len() == 1 {
                output::output_as_script(&plans[0], path)
            } else {
                output::output_bundle_as_script(&plans, path)
            };
            if let Err(e) = result {
                eprintln!("[loct][error] Failed to write script: {}", e);
                return DispatchResult::Exit(1);
            }
            if !global.quiet {
                println!("Script written to: {}", path.display());
            }
        } else if plans.len() == 1 {
            print!("{}", output::format_as_script(&plans[0]));
        } else {
            print!("{}", output::format_bundle_as_script(&plans));
        }
    } else {
        // Default: markdown
        if let Some(ref path) = opts.output {
            let result = if plans.len() == 1 {
                output::output_as_markdown(&plans[0], path)
            } else {
                output::output_bundle_as_markdown(&plans, path)
            };
            if let Err(e) = result {
                eprintln!("[loct][error] Failed to write markdown: {}", e);
                return DispatchResult::Exit(1);
            }
            if !global.quiet {
                println!("Report written to: {}", path.display());
            }

            // Auto-open if not suppressed
            if !opts.no_open {
                #[cfg(target_os = "macos")]
                {
                    let _ = std::process::Command::new("open").arg(path).spawn();
                }
            }
        } else {
            // Print to stdout
            if plans.len() == 1 {
                println!("{}", output::format_as_markdown(&plans[0]));
            } else {
                println!("{}", output::format_bundle_as_markdown(&plans));
            }
        }
    }

    DispatchResult::Exit(0)
}

#[cfg(test)]
mod tests {
    use super::build_audit_json;
    use super::compute_hotspot_rows;
    use crate::analyzer::audit_report::AuditFindings;
    use crate::analyzer::dead_parrots::DeadExport;
    use crate::snapshot::{GraphEdge, Snapshot};
    use crate::types::FileAnalysis;

    /// F8 — two `use` lines from the same file to the same target must
    /// count as one importer, not two. `data.rs` had 122 raw edges vs 70
    /// distinct importers before this dedup.
    #[test]
    fn compute_hotspot_rows_dedups_repeated_importer_edges() {
        let mut snapshot = Snapshot::new(vec![".".to_string()]);
        snapshot.files.push(FileAnalysis::new("a.rs".to_string()));
        snapshot.files.push(FileAnalysis::new("b.rs".to_string()));
        // A imports B via two separate `use` lines.
        snapshot.edges.push(GraphEdge {
            from: "a.rs".to_string(),
            to: "b.rs".to_string(),
            label: "import".to_string(),
        });
        snapshot.edges.push(GraphEdge {
            from: "a.rs".to_string(),
            to: "b.rs".to_string(),
            label: "import".to_string(),
        });

        let rows = compute_hotspot_rows(&snapshot);
        let (_, b_in_degree, _, _) = rows
            .iter()
            .find(|(path, ..)| path.as_str() == "b.rs")
            .expect("b.rs must appear as a row");
        assert_eq!(*b_in_degree, 1);
    }

    /// F8 — an edge endpoint that never resolved to a real snapshot file (a
    /// phantom node, e.g. a bare `"scripts"` specifier) must never appear as
    /// a hotspot row and must never inflate a real file's degree.
    #[test]
    fn compute_hotspot_rows_ignores_phantom_endpoints() {
        let mut snapshot = Snapshot::new(vec![".".to_string()]);
        snapshot.files.push(FileAnalysis::new("a.rs".to_string()));
        // "scripts" is not in snapshot.files — an unresolved import target.
        snapshot.edges.push(GraphEdge {
            from: "a.rs".to_string(),
            to: "scripts".to_string(),
            label: "import".to_string(),
        });

        let rows = compute_hotspot_rows(&snapshot);
        assert!(
            !rows.iter().any(|(path, ..)| path.as_str() == "scripts"),
            "a phantom node must never appear as a hotspot row"
        );
        let (_, a_in_degree, a_out_degree, _) = rows
            .iter()
            .find(|(path, ..)| path.as_str() == "a.rs")
            .expect("a.rs must appear as a row");
        assert_eq!(*a_in_degree, 0);
        assert_eq!(
            *a_out_degree, 0,
            "an edge into a phantom node must not count toward out-degree either"
        );
    }

    /// F8 — `loc` rides along as an additive field on every row.
    #[test]
    fn compute_hotspot_rows_carries_loc() {
        let mut snapshot = Snapshot::new(vec![".".to_string()]);
        let mut a = FileAnalysis::new("a.rs".to_string());
        a.loc = 42;
        snapshot.files.push(a);

        let rows = compute_hotspot_rows(&snapshot);
        let (_, _, _, loc) = rows
            .iter()
            .find(|(path, ..)| path.as_str() == "a.rs")
            .expect("a.rs must appear as a row");
        assert_eq!(*loc, 42);
    }

    fn dead_export(symbol: &str, line: usize) -> DeadExport {
        DeadExport {
            file: "src/lib.rs".into(),
            symbol: symbol.into(),
            line: Some(line),
            confidence: "high".into(),
            reason: "unused export".into(),
            open_url: None,
            is_test: false,
            action: "delete_candidate".to_string(),
            entrypoint: false,
        }
    }

    #[test]
    fn test_audit_json_is_full_by_default() {
        let findings = AuditFindings {
            dead_exports: (0..3)
                .map(|idx| dead_export(&format!("dead_{idx}"), idx + 1))
                .collect(),
            ..AuditFindings::default()
        };

        let json = build_audit_json(&findings, None);
        let items = json["dead_exports"]["items"]
            .as_array()
            .expect("dead export items");

        assert_eq!(items.len(), 3);
        assert!(json["dead_exports"].get("truncated").is_none());
    }

    #[test]
    fn test_audit_json_calls_out_explicit_limit() {
        let findings = AuditFindings {
            dead_exports: (0..3)
                .map(|idx| dead_export(&format!("dead_{idx}"), idx + 1))
                .collect(),
            ..AuditFindings::default()
        };

        let json = build_audit_json(&findings, Some(2));
        let items = json["dead_exports"]["items"]
            .as_array()
            .expect("dead export items");

        assert_eq!(items.len(), 2);
        assert_eq!(json["dead_exports"]["omitted"].as_u64(), Some(1));
        assert_eq!(json["dead_exports"]["truncated"].as_bool(), Some(true));
    }

    fn dead_export_with_file(file: &str, symbol: &str, line: usize) -> DeadExport {
        DeadExport {
            file: file.into(),
            symbol: symbol.into(),
            line: Some(line),
            confidence: "high".into(),
            reason: "unused export".into(),
            open_url: None,
            is_test: false,
            action: "delete_candidate".to_string(),
            entrypoint: false,
        }
    }

    #[test]
    fn w1_06_dead_path_filter_is_honored() {
        use super::filter_dead_by_path;

        let mut dead = vec![
            dead_export_with_file("src/foo/a.rs", "sym_a", 10),
            dead_export_with_file("src/foo/sub/b.rs", "sym_b", 20),
            dead_export_with_file("src/other/c.rs", "sym_c", 30),
            dead_export_with_file("distribution/script.sh", "func_d", 40),
        ];

        // Filter to src/foo subtree
        let res = filter_dead_by_path(&mut dead, Some("src/foo"), false);
        assert!(res.is_ok());
        assert_eq!(dead.len(), 2);
        assert_eq!(dead[0].file, "src/foo/a.rs");
        assert_eq!(dead[1].file, "src/foo/sub/b.rs");

        // Refusal when with_shadows is enabled
        let mut dead2 = vec![dead_export_with_file("src/foo/a.rs", "sym_a", 10)];
        let res_shadows = filter_dead_by_path(&mut dead2, Some("src/foo"), true);
        assert!(res_shadows.is_err());
        assert!(res_shadows.unwrap_err().contains("--with-shadows"));

        // Refusal on invalid regex pattern
        let mut dead3 = vec![dead_export_with_file("src/foo/a.rs", "sym_a", 10)];
        let res_invalid = filter_dead_by_path(&mut dead3, Some("[invalid"), false);
        assert!(res_invalid.is_err());
        assert!(res_invalid.unwrap_err().contains("invalid --path regex"));
    }
}
