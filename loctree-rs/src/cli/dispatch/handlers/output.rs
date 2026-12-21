//! Output-related command handlers
//!
//! Handles: lint, dist

use super::super::super::command::{DistOptions, LintOptions};
use super::super::{DispatchResult, GlobalOptions, load_or_create_snapshot_for_roots};
use crate::progress::Spinner;

/// Handle the lint command - run linting checks
pub fn handle_lint_command(opts: &LintOptions, global: &GlobalOptions) -> DispatchResult {
    use std::path::PathBuf;

    use crate::analyzer::policy::{
        PolicyReport, PolicySeverity, discover_policy_path, evaluate_policy, load_policy,
    };
    use crate::analyzer::report::CommandGap;

    let sarif_mode = opts.sarif;
    let show_output = !global.quiet && !sarif_mode;

    // Show spinner unless in quiet/json mode
    let spinner = if show_output && !global.json {
        Some(Spinner::new("Running lint checks..."))
    } else {
        None
    };

    // Load snapshot (auto-scan if missing) using ALL provided roots.
    // This is critical for Tauri projects where FE and BE roots are passed separately
    // (e.g. `src` + `src-tauri/src`).
    let roots: Vec<PathBuf> = if opts.roots.is_empty() {
        vec![PathBuf::from(".")]
    } else {
        opts.roots.clone()
    };

    // Fail fast on invalid roots to avoid misleading "missing handlers" noise.
    let missing_roots: Vec<&PathBuf> = roots.iter().filter(|p| !p.exists()).collect();
    if !missing_roots.is_empty() {
        if let Some(s) = spinner {
            s.finish_clear();
        }
        if show_output {
            eprintln!("[loct][lint] Invalid root path(s):");
            for root in missing_roots {
                eprintln!("  - {}", root.display());
            }
        }
        return DispatchResult::Exit(2);
    }

    let loaded_policy = match discover_policy_path(&roots, opts.policy.as_deref()) {
        Ok(Some(path)) => match load_policy(&path) {
            Ok(cfg) => Some((path, cfg)),
            Err(err) => {
                if let Some(s) = spinner {
                    s.finish_error(&err);
                } else {
                    eprintln!("[loct][lint][error] {err}");
                }
                return DispatchResult::Exit(2);
            }
        },
        Ok(None) => None,
        Err(err) => {
            if let Some(s) = spinner {
                s.finish_error(&err);
            } else {
                eprintln!("[loct][lint][error] {err}");
            }
            return DispatchResult::Exit(2);
        }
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

    let mut issues_found = 0;
    let mut missing_gaps: Vec<CommandGap> = Vec::new();
    let mut pipeline_summary = serde_json::json!({});
    let mut event_gaps_json: Vec<serde_json::Value> = Vec::new();
    let mut entrypoint_drift_count = 0usize;

    let policy_report = if let Some((policy_path, policy_cfg)) = loaded_policy {
        let violations = match evaluate_policy(&snapshot, &policy_cfg) {
            Ok(v) => v,
            Err(err) => {
                if let Some(s) = spinner {
                    s.finish_error(&err);
                } else {
                    eprintln!("[loct][lint][error] {err}");
                }
                return DispatchResult::Exit(2);
            }
        };
        PolicyReport {
            policy_path: Some(policy_path.display().to_string()),
            rules_evaluated: policy_cfg.rule_count(),
            violations,
        }
    } else {
        PolicyReport::default()
    };

    let policy_errors = policy_report.count_severity(PolicySeverity::Error);
    let policy_warnings = policy_report.count_severity(PolicySeverity::Warning);
    let policy_infos = policy_report.count_severity(PolicySeverity::Info);
    issues_found += policy_errors;

    // Check for missing handlers if requested
    let run_handler_checks = opts.fail || opts.tauri || sarif_mode;
    if run_handler_checks {
        for bridge in &snapshot.command_bridges {
            if !bridge.has_handler && bridge.is_called {
                missing_gaps.push(CommandGap {
                    name: bridge.name.clone(),
                    confidence: None,
                    locations: bridge.frontend_calls.clone(),
                    implementation_name: None,
                    string_literal_matches: Vec::new(),
                });
            }
        }

        if !missing_gaps.is_empty() {
            issues_found += missing_gaps.len();

            if show_output {
                eprintln!(
                    "[loct][lint] {} missing Tauri handlers:",
                    missing_gaps.len()
                );
                for gap in &missing_gaps {
                    eprintln!("  - {}", gap.name);
                }
            }
        }
    }

    // Check for problematic event bridges if requested
    let run_event_checks = opts.fail || sarif_mode;
    if run_event_checks {
        let scan = crate::analyzer::root_scan::scan_results_from_snapshot(&snapshot);
        pipeline_summary = crate::analyzer::pipelines::build_pipeline_summary(
            &scan.global_analyses,
            &None,
            &None,
            &scan.global_fe_commands,
            &scan.global_be_commands,
            &scan.global_fe_payloads,
            &scan.global_be_payloads,
        );
        let events = &pipeline_summary["events"];
        let gaps: Vec<_> = events["ghostEmits"]
            .as_array()
            .into_iter()
            .flatten()
            .chain(events["orphanListeners"].as_array().into_iter().flatten())
            .collect();
        event_gaps_json = gaps.iter().map(|v| (*v).clone()).collect();
        if opts.fail && !gaps.is_empty() {
            issues_found += gaps.len();
            if show_output {
                eprintln!(
                    "[loct][lint] {} event gaps require runtime review:",
                    gaps.len()
                );
                for gap in gaps.iter().take(5) {
                    eprintln!(
                        "  - {} ({})",
                        gap["name"].as_str().unwrap_or("?"),
                        gap["evidence"].as_str().unwrap_or("indexed gap")
                    );
                }
            }
        }
    }

    if opts.entrypoints {
        let drift = &snapshot.metadata.entrypoint_drift;
        let entrypoints = &snapshot.metadata.entrypoints;
        let drift_count = drift.declared_missing.len()
            + drift.declared_without_marker.len()
            + drift.code_only_entrypoints.len()
            + drift.declared_unresolved.len();
        entrypoint_drift_count = drift_count;
        if show_output {
            if entrypoints.is_empty() {
                eprintln!("[loct][lint] No entrypoints detected");
            } else {
                eprintln!("[loct][lint] Entrypoints ({}):", entrypoints.len());
                for entry in entrypoints.iter().take(10) {
                    let kinds = if entry.kinds.is_empty() {
                        "unknown".to_string()
                    } else {
                        entry.kinds.join(", ")
                    };
                    eprintln!("  - {} ({})", entry.path, kinds);
                }
                if entrypoints.len() > 10 {
                    eprintln!("  ... and {} more", entrypoints.len() - 10);
                }
            }
        }
        if drift_count > 0 {
            issues_found += drift_count;
            if show_output {
                eprintln!("[loct][lint] Entrypoint drift detected:");
                for item in &drift.declared_missing {
                    eprintln!("  - missing: {} ({})", item.path, item.source);
                }
                for item in &drift.declared_without_marker {
                    eprintln!("  - no marker: {} ({})", item.path, item.source);
                }
                for item in &drift.declared_unresolved {
                    eprintln!("  - unresolved: {} ({})", item.path, item.source);
                }
                for item in &drift.code_only_entrypoints {
                    eprintln!("  - code-only: {}", item.path);
                }
            }
        } else if show_output {
            eprintln!("[loct][lint] No entrypoint drift detected");
        }
    }

    // Determine exit code based on findings and --fail flag
    let exit_code = if opts.fail && issues_found > 0 { 1 } else { 0 };
    let total_policy_advisories = policy_warnings + policy_infos;

    if let Some(s) = spinner {
        if issues_found > 0 {
            s.finish_warning(&format!("Found {} issue(s)", issues_found));
        } else if total_policy_advisories > 0 {
            s.finish_warning(&format!(
                "No error issues found ({total_policy_advisories} policy warning/info)"
            ));
        } else {
            s.finish_success("No issues found");
        }
    } else if show_output {
        let summary = if issues_found == 0 && total_policy_advisories == 0 {
            "[loct][lint] No issues found".to_string()
        } else if issues_found == 0 {
            format!(
                "[loct][lint] No error issues found ({total_policy_advisories} policy warning/info)"
            )
        } else {
            format!("[loct][lint] Found {} issue(s)", issues_found)
        };
        // `--json` keeps stdout machine-parseable: the status line is a
        // diagnostic, so it goes to stderr there.
        if global.json {
            eprintln!("{summary}");
        } else {
            println!("{summary}");
        }
    }

    if show_output && !global.json && !policy_report.violations.is_empty() {
        println!(
            "[loct][lint][policy] {} violation(s) from {}:",
            policy_report.violations.len(),
            policy_report
                .policy_path
                .as_deref()
                .unwrap_or(".loctree/policy.toml")
        );
        for v in &policy_report.violations {
            let loc = match v.line {
                Some(line) => format!("{}:{}", v.file, line),
                None => v.file.clone(),
            };
            println!(
                "  [{}] {}: {} - {}",
                v.severity.as_str(),
                v.rule_id,
                loc,
                v.message
            );
            if !v.path.is_empty() {
                println!("    path: {}", v.path.join(" -> "));
            }
        }
    }

    if global.json && !opts.sarif {
        let payload = serde_json::json!({
            "policy_path": policy_report.policy_path,
            "rules_evaluated": policy_report.rules_evaluated,
            "violations": policy_report.violations,
            "missing_handlers": missing_gaps,
            "event_gaps": event_gaps_json,
            "summary": {
                "errors": policy_errors,
                "warnings": policy_warnings,
                "infos": policy_infos,
                "missing_handlers": missing_gaps.len(),
                "event_gaps": event_gaps_json.len(),
                "entrypoint_drift": entrypoint_drift_count,
                "total_issues": issues_found,
            }
        });
        match serde_json::to_string_pretty(&payload) {
            Ok(json) => println!("{json}"),
            Err(err) => {
                eprintln!("[loct][error] Failed to emit lint JSON: {}", err);
                return DispatchResult::Exit(1);
            }
        }
    }

    // Output SARIF format if requested
    if opts.sarif {
        let inputs = crate::analyzer::sarif::SarifInputs {
            duplicate_exports: &[],
            missing_handlers: &missing_gaps,
            unused_handlers: &[],
            dead_exports: &[],
            circular_imports: &[],
            pipeline_summary: &pipeline_summary,
            policy_violations: &policy_report.violations,
            snapshot: Some(&snapshot),
        };
        if let Err(err) = crate::analyzer::sarif::print_sarif(inputs) {
            eprintln!("[loct][error] Failed to emit SARIF: {}", err);
            return DispatchResult::Exit(1);
        }
    }

    DispatchResult::Exit(exit_code)
}

/// Handle the dist command - analyze bundle using source maps
pub fn handle_dist_command(opts: &DistOptions, global: &GlobalOptions) -> DispatchResult {
    use crate::analyzer::dist::analyze_distribution_with_options;
    use crate::analyzer::root_scan::scan_results_from_snapshot;

    let spinner = if !global.quiet && !global.json {
        Some(Spinner::new("Analyzing bundle distribution..."))
    } else {
        None
    };

    let source_map_paths = if opts.source_maps.is_empty() {
        if let Some(s) = spinner {
            s.finish_error("at least one --source-map is required");
        } else {
            eprintln!("[loct][error] at least one --source-map is required");
        }
        return DispatchResult::Exit(1);
    } else {
        opts.source_maps.clone()
    };

    let src_path = match &opts.src {
        Some(p) => p.clone(),
        None => {
            if let Some(s) = spinner {
                s.finish_error("--src is required");
            } else {
                eprintln!("[loct][error] --src is required");
            }
            return DispatchResult::Exit(1);
        }
    };

    match analyze_distribution_with_options(
        &source_map_paths,
        &src_path,
        super::super::acquire_options_from_global(global),
    ) {
        Ok((result, snapshot)) => {
            let serialized = if global.json || opts.report_path.is_some() {
                match serde_json::to_string_pretty(&result) {
                    Ok(json) => Some(json),
                    Err(e) => {
                        eprintln!("[loct][error] Failed to serialize results: {}", e);
                        return DispatchResult::Exit(1);
                    }
                }
            } else {
                None
            };

            // Artifact writes use the same Exact `--src` root as the scan.
            // Walking up to the project root would overwrite the parent atlas
            // with a child-scoped snapshot tagged as the parent repo.
            let snapshot_root = crate::snapshot::resolve_snapshot_root_with_strategy(
                std::slice::from_ref(&src_path),
                crate::snapshot::SnapshotRootStrategy::Exact,
            );
            let scan_results = scan_results_from_snapshot(&snapshot);
            let artifact_args = crate::args::ParsedArgs {
                verbose: global.verbose,
                library_mode: global.library_mode,
                python_library: global.python_library,
                ..Default::default()
            };

            if let Err(err) = crate::snapshot::write_auto_artifacts(
                &snapshot_root,
                std::slice::from_ref(&src_path),
                &scan_results,
                &artifact_args,
                Some(&snapshot.metadata),
                Some(result.clone()),
            ) {
                eprintln!(
                    "[loct][warn] dist artifacts were not refreshed under {}: {}",
                    crate::snapshot::Snapshot::artifacts_dir(&snapshot_root).display(),
                    err
                );
            } else if !global.quiet {
                eprintln!(
                    "[loct][dist] refreshed report artifacts under {}",
                    crate::snapshot::Snapshot::artifacts_dir(&snapshot_root).display()
                );
            }

            if let Some(report_path) = &opts.report_path {
                if let Some(parent) = report_path.parent()
                    && let Err(e) = std::fs::create_dir_all(parent)
                {
                    eprintln!(
                        "[loct][error] Failed to create report directory {}: {}",
                        parent.display(),
                        e
                    );
                    return DispatchResult::Exit(1);
                }

                if let Err(e) =
                    std::fs::write(report_path, serialized.as_deref().unwrap_or_default())
                {
                    eprintln!(
                        "[loct][error] Failed to write dist report {}: {}",
                        report_path.display(),
                        e
                    );
                    return DispatchResult::Exit(1);
                }
            }

            if let Some(s) = spinner {
                s.finish_success(&format!(
                    "Ranked {} runtime candidate(s), {} dead export(s) across {} source map(s) ({})",
                    result.candidates.len(),
                    result.dead_exports.len(),
                    result.source_maps,
                    result.reduction
                ));
            }

            if global.json {
                println!("{}", serialized.as_deref().unwrap_or_default());
            } else {
                let boot_chunks = result
                    .chunks
                    .iter()
                    .filter(|chunk| {
                        matches!(chunk.role, crate::analyzer::dist::DistChunkRole::Boot)
                    })
                    .count();
                let feature_chunks = result.chunks.len().saturating_sub(boot_chunks);

                println!("Bundle Analysis:");
                println!("  Source maps:      {}", result.source_maps);
                println!("  Source exports:   {}", result.source_exports);
                println!("  Bundled exports: {}", result.bundled_exports);
                println!("  Dead exports:    {}", result.dead_exports.len());
                println!("  Runtime candidates: {}", result.candidates.len());
                println!("  Reduction:       {}", result.reduction);
                println!("  Analysis level:  {}", result.analysis_level.as_str());
                println!("  Bundle coverage: {}%", result.coverage_pct);
                println!("  Entrypoints:     {}", result.entrypoints.summary());
                if result.type_only_skipped > 0 {
                    println!(
                        "  Type-only exports skipped: {} (erased at compile time, not bundle findings)",
                        result.type_only_skipped
                    );
                }
                if !result.chunks.is_empty() {
                    println!("  Boot chunks:     {}", boot_chunks);
                    println!("  Feature chunks:  {}", feature_chunks);
                }
                if let Some(report_path) = &opts.report_path {
                    println!("  Report:          {}", report_path.display());
                }
                println!();

                if !result.candidate_counts.is_empty() {
                    println!("Candidate classes:");
                    for (class_name, count) in &result.candidate_counts {
                        println!("  {:<20} {}", class_name, count);
                    }
                    println!();
                }

                if !result.candidates.is_empty() {
                    println!("Top runtime candidates:");
                    for candidate in result.candidates.iter().take(20) {
                        println!(
                            "  [{}][{}] {} ({}) in {}:{}",
                            candidate.class_name.as_str(),
                            candidate.confidence.as_str(),
                            candidate.name,
                            candidate.kind,
                            candidate.file,
                            candidate.line
                        );
                        if let Some(note) = candidate.notes.first() {
                            println!("      {}", note);
                        }
                    }
                    if result.candidates.len() > 20 {
                        println!("  ... and {} more", result.candidates.len() - 20);
                    }
                } else {
                    println!("No runtime-local candidates found across analyzed chunks.");
                }
            }

            DispatchResult::Exit(0)
        }
        Err(e) => {
            if let Some(s) = spinner {
                s.finish_error(&format!("Analysis failed: {}", e));
            } else {
                eprintln!("[loct][error] {}", e);
            }
            DispatchResult::Exit(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    /// `loct dist --src <child>` already writes the atlas under the selected
    /// child. This regression pins the remaining coordinate defect: the child
    /// manifest and canonical root must name that same child, and every
    /// repo-verified path must exist there. The parent atlas is a real context
    /// atlas, and it plus the parent source stay byte-for-byte. Relative and
    /// absolute `--src` each use a fresh fixture. Project resolution of the
    /// Git parent stays on the parent.
    #[test]
    #[serial_test::serial]
    fn dist_selected_src_keeps_exact_canonical_root() {
        exercise_selected_src(false);
        exercise_selected_src(true);
    }

    fn exercise_selected_src(absolute_src: bool) {
        let fixture = tempfile::TempDir::new().expect("owned dist fixture");
        let parent = fixture.path();
        let src = parent.join("src");
        std::fs::create_dir_all(parent.join("dist")).expect("dist dir");
        std::fs::create_dir_all(&src).expect("src dir");
        std::fs::write(parent.join(".gitignore"), ".loctree/\n").expect("gitignore");
        std::fs::write(
            parent.join("tsconfig.json"),
            "{\n  \"compilerOptions\": { \"target\": \"ES2020\", \"module\": \"ESNext\" }\n}\n",
        )
        .expect("tsconfig");
        std::fs::write(parent.join("sibling.ts"), b"export const parentOnly = 7;\n")
            .expect("sibling");
        std::fs::write(
            src.join("index.ts"),
            "export const shared = 1;\nexport const clientOnly = 2;\nexport const adminOnly = 3;\nexport const dead = 4;\n",
        )
        .expect("index");
        let map = |file: &str, names: &str| {
            format!(
                "{{\"version\":3,\"file\":\"{file}\",\"sources\":[\"src/index.ts\"],\"names\":{names},\"mappings\":\"AAAAA,CAAAC\"}}\n"
            )
        };
        std::fs::write(
            parent.join("dist/client.js.map"),
            map("client.js", "[\"shared\",\"clientOnly\"]"),
        )
        .expect("client map");
        std::fs::write(
            parent.join("dist/admin.js.map"),
            map("admin.js", "[\"shared\",\"adminOnly\"]"),
        )
        .expect("admin map");

        git(parent, &["init", "-b", "main"]);
        git(parent, &["add", "."]);
        git(parent, &["commit", "-m", "seed selected-root fixture"]);
        let head = git_stdout(parent, &["rev-parse", "HEAD"]);
        let short_head = git_stdout(parent, &["rev-parse", "--short", "HEAD"]);
        assert!(!head.is_empty(), "fixture HEAD");
        assert!(
            head.starts_with(&short_head),
            "short HEAD {short_head} is not a prefix of {head}"
        );

        let _cwd = CurrentDirGuard::set(parent);
        let (cache, _cache_guard) = crate::snapshot::test_env::isolated_cache();
        let parent_canon = parent.canonicalize().expect("parent canon");
        let src_canon = src.canonicalize().expect("src canon");
        assert!(
            !parent_canon.join("index.ts").is_file(),
            "the Git parent must not contain the child source"
        );
        assert!(src_canon.join("index.ts").is_file());

        let project_src = crate::snapshot::resolve_snapshot_root(std::slice::from_ref(&src_canon));
        assert_eq!(
            project_src.canonicalize().expect("project src"),
            parent_canon,
            "Project strategy from a marker-less child still names the Git parent"
        );
        let project_dot = crate::snapshot::resolve_snapshot_root(&[PathBuf::from(".")]);
        assert_eq!(
            project_dot.canonicalize().expect("project dot"),
            parent_canon,
            "default project resolution from the Git parent stays on that parent"
        );

        let context_opts = crate::pack::ContextOptions {
            project: Some(parent_canon.clone()),
            no_aicx: true,
            root_strategy: crate::snapshot::SnapshotRootStrategy::Project,
            ..crate::pack::ContextOptions::default()
        };
        match super::super::context::run(
            &context_opts,
            &GlobalOptions {
                quiet: true,
                ..GlobalOptions::default()
            },
        ) {
            DispatchResult::Exit(0) => {}
            DispatchResult::Exit(code) => panic!("parent context exited {code}"),
            DispatchResult::ShowHelp
            | DispatchResult::ShowLegacyHelp
            | DispatchResult::ShowFullHelp
            | DispatchResult::ShowVersion
            | DispatchResult::Continue(_) => panic!("parent context did not exit"),
        }

        let parent_atlas = super::super::context::atlas::atlas_dir_for_project(&parent_canon);
        let parent_manifest = read_json(&parent_atlas.join("manifest.json"));
        let parent_core = read_json(&parent_atlas.join("00-core-map.full.json"));
        let _parent_structural = read_json(&parent_atlas.join("01-structural-map.full.json"));
        assert_same_dir(
            "parent manifest.project",
            parent_manifest["project"].as_str().unwrap_or(""),
            &parent_canon,
        );
        assert_same_dir(
            "parent canonical_root",
            parent_core["project"]["canonical_root"]
                .as_str()
                .unwrap_or(""),
            &parent_canon,
        );
        assert!(
            !src.join(".loctree").exists(),
            "child atlas must be absent until this dist invocation"
        );
        let parent_atlas_before = tree_bytes(&parent_atlas);
        let source_before = source_bytes(parent);

        let src_arg = if absolute_src {
            src_canon.clone()
        } else {
            PathBuf::from("src")
        };
        run_dist(src_arg, &cache);
        assert!(
            super::super::context::atlas::atlas_dir_for_project(&src_canon)
                .join("manifest.json")
                .is_file(),
            "this dist invocation did not write the child atlas"
        );
        assert!(
            !src.join(".loctree").exists(),
            "dist must not plant an in-tree atlas"
        );
        assert_selected_identity(&src_canon, &parent_canon, &short_head);
        assert_eq!(
            tree_bytes(&parent_atlas),
            parent_atlas_before,
            "parent atlas bytes changed"
        );
        assert_eq!(
            source_bytes(parent),
            source_before,
            "parent or child source bytes changed"
        );
    }

    fn run_dist(src: PathBuf, cache: &tempfile::TempDir) {
        let report = cache
            .path()
            .join(format!("dist-{}.json", src.is_absolute()));
        let opts = DistOptions {
            source_maps: vec![
                PathBuf::from("dist/client.js.map"),
                PathBuf::from("dist/admin.js.map"),
            ],
            src: Some(src),
            report_path: Some(report.clone()),
        };
        let global = GlobalOptions {
            quiet: true,
            ..GlobalOptions::default()
        };
        match handle_dist_command(&opts, &global) {
            DispatchResult::Exit(0) => {}
            DispatchResult::Exit(code) => panic!("dist exited {code}"),
            DispatchResult::ShowHelp
            | DispatchResult::ShowLegacyHelp
            | DispatchResult::ShowFullHelp
            | DispatchResult::ShowVersion
            | DispatchResult::Continue(_) => panic!("dist did not exit"),
        }
        let report_json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&report).expect("dist report"))
                .expect("report json");
        let level = report_json["analysisLevel"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        assert!(
            matches!(level.as_str(), "file" | "line" | "symbol" | "mixed"),
            "dist kept a static analysis level, got {level}"
        );
        let maps = report_json["sourceMaps"].as_u64().unwrap_or(0);
        assert!(maps >= 1, "dist saw source maps");
    }

    fn assert_selected_identity(src: &Path, parent: &Path, short_head: &str) {
        let atlas = super::super::context::atlas::atlas_dir_for_project(src);
        let manifest: serde_json::Value = read_json(&atlas.join("manifest.json"));
        let core: serde_json::Value = read_json(&atlas.join("00-core-map.full.json"));
        let structural: serde_json::Value = read_json(&atlas.join("01-structural-map.full.json"));
        let receipt: serde_json::Value = read_json(&atlas.join("receipt.json"));

        let manifest_project = manifest["project"].as_str().unwrap_or("");
        let canonical = core["project"]["canonical_root"].as_str().unwrap_or("");
        let receipt_project = receipt["project"].as_str().unwrap_or("");
        assert_same_dir("manifest.project", manifest_project, src);
        assert_same_dir("canonical_root", canonical, src);
        assert_same_dir("atlas receipt project", receipt_project, src);
        assert_ne!(
            PathBuf::from(canonical)
                .canonicalize()
                .unwrap_or_else(|_| PathBuf::from(canonical)),
            parent.canonicalize().expect("parent"),
            "canonical root must not be the Git parent"
        );

        let commit = core["project"]["commit"].as_str().unwrap_or("");
        assert_eq!(commit, short_head, "child atlas records the fixture HEAD");
        assert!(
            core["project"]["branch"]
                .as_str()
                .is_some_and(|b| !b.is_empty()),
            "child atlas records the fixture branch"
        );

        let mut verified = Vec::new();
        collect_repo_verified_paths(&structural["structural"], &mut verified);
        assert!(
            verified.iter().any(|path| path == "index.ts"),
            "structural map omitted index.ts: {verified:?}"
        );
        for rel in &verified {
            assert!(
                src.join(rel).is_file(),
                "repo_verified {rel} does not resolve under the selected root {}",
                src.display()
            );
        }
    }

    fn collect_repo_verified_paths(structural: &serde_json::Value, out: &mut Vec<String>) {
        if let Some(files) = structural.get("files").and_then(|v| v.as_array()) {
            for file in files {
                if file["authority"].as_str() == Some("repo_verified")
                    && let Some(path) = file["path"].as_str()
                    && !path.is_empty()
                {
                    out.push(path.to_string());
                }
            }
        }
        if let Some(symbols) = structural.get("symbols").and_then(|v| v.as_array()) {
            for symbol in symbols {
                if symbol["authority"].as_str() == Some("repo_verified")
                    && let Some(path) = symbol["file"].as_str()
                    && !path.is_empty()
                {
                    out.push(path.to_string());
                }
            }
        }
    }

    fn assert_same_dir(label: &str, declared: &str, selected: &Path) {
        let declared_path = PathBuf::from(declared);
        let declared_canon = declared_path
            .canonicalize()
            .unwrap_or_else(|_| declared_path.clone());
        assert_eq!(
            declared_canon,
            selected.canonicalize().expect(label),
            "{label} was {declared}"
        );
    }

    fn read_json(path: &Path) -> serde_json::Value {
        let bytes =
            std::fs::read(path).unwrap_or_else(|err| panic!("read {}: {err}", path.display()));
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|err| panic!("json {}: {err}", path.display()))
    }

    fn source_bytes(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let mut out = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let entries = std::fs::read_dir(&dir)
                .unwrap_or_else(|err| panic!("read {}: {err}", dir.display()));
            for entry in entries {
                let path = entry.expect("dir entry").path();
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if name == ".git" || name == ".loctree" {
                    continue;
                }
                if path.is_dir() {
                    stack.push(path);
                } else {
                    let bytes = std::fs::read(&path).expect("source bytes");
                    out.push((path, bytes));
                }
            }
        }
        out.sort_by(|left, right| left.0.cmp(&right.0));
        out
    }

    fn tree_bytes(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let mut out = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let entries = std::fs::read_dir(&dir)
                .unwrap_or_else(|err| panic!("read {}: {err}", dir.display()));
            for entry in entries {
                let entry = entry.expect("dir entry");
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    let bytes = std::fs::read(&path).expect("file bytes");
                    out.push((path, bytes));
                }
            }
        }
        out.sort_by(|left, right| left.0.cmp(&right.0));
        out
    }

    fn git(root: &Path, args: &[&str]) {
        let status = Command::new("git")
            .args([
                "-c",
                "user.email=loctree-test@example.com",
                "-c",
                "user.name=Loctree Test",
            ])
            .args(args)
            .current_dir(root)
            .status()
            .expect("git");
        assert!(status.success(), "git {args:?} failed");
    }

    fn git_stdout(root: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .args(args)
            .current_dir(root)
            .output()
            .expect("git output");
        assert!(output.status.success(), "git {args:?} failed");
        String::from_utf8(output.stdout)
            .expect("utf8")
            .trim()
            .to_string()
    }

    struct CurrentDirGuard {
        original: PathBuf,
    }

    impl CurrentDirGuard {
        fn set(dir: &Path) -> Self {
            let original = std::env::current_dir().expect("cwd");
            std::env::set_current_dir(dir).expect("set cwd");
            Self { original }
        }
    }

    impl Drop for CurrentDirGuard {
        fn drop(&mut self) {
            let _ = std::env::set_current_dir(&self.original);
        }
    }
}
