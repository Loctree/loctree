//! Parsers for output/reporting commands: report, findings, info, lint, diff, jq_query.
//!
//! These commands generate reports, output analysis results, and support different formats.

use std::path::PathBuf;

use crate::args::set_path_once;

use super::super::command::{
    AnchorsOptions, Command, DiffOptions, FindingsOptions, GlobalOptions, HelpOptions, InfoOptions,
    InsightsOptions, JqQueryOptions, LintOptions, ManifestsOptions, ParsedCommand,
    PipelinesOptions, ReportOptions, SuppressionsOptions,
};
use super::helpers::is_jq_filter;

/// Parse `loct anchors --format json [PATH]`.
pub(super) fn parse_anchors_command(args: &[String]) -> Result<Command, String> {
    if args
        .iter()
        .any(|arg| matches!(arg.as_str(), "--help" | "-h"))
    {
        return Err("loct anchors - Emit the deterministic loctree.anchors.v1 catalog\n\nUSAGE:\n    loct anchors --format json [PATH]\n\nOPTIONS:\n    --format json   Emit the frozen JSON contract (required format)\n    --help, -h      Show this help message"
            .to_string());
    }

    let mut opts = AnchorsOptions::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--format" => {
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| "--format requires a value (json)".to_string())?;
                if value != "json" {
                    return Err(format!(
                        "unsupported anchors format '{value}'; expected json"
                    ));
                }
                i += 2;
            }
            value if value.starts_with("--format=") => {
                let format = value.trim_start_matches("--format=");
                if format != "json" {
                    return Err(format!(
                        "unsupported anchors format '{format}'; expected json"
                    ));
                }
                i += 1;
            }
            value if !value.starts_with('-') && opts.root.is_none() => {
                opts.root = Some(PathBuf::from(value));
                i += 1;
            }
            value => return Err(format!("Unknown option '{value}' for 'anchors' command.")),
        }
    }
    Ok(Command::Anchors(opts))
}

/// Parse `loct info [path]` command - show snapshot metadata.
pub(super) fn parse_info_command(args: &[String]) -> Result<Command, String> {
    // Check for help flag first
    if args.iter().any(|a| a == "--help" || a == "-h") {
        return Err(Command::format_command_help("info")
            .expect("info help topic")
            .to_string());
    }

    let mut opts = InfoOptions::default();
    let mut i = 0;

    while i < args.len() {
        let arg = &args[i];
        match arg.as_str() {
            _ if !arg.starts_with('-') => {
                opts.root = Some(PathBuf::from(arg));
                i += 1;
            }
            _ => {
                return Err(format!("Unknown option '{}' for 'info' command.", arg));
            }
        }
    }

    Ok(Command::Info(opts))
}

/// Parse `loct lint [options]` command - structural lint and policy checks.
pub(super) fn parse_lint_command(args: &[String]) -> Result<Command, String> {
    // Check for help flag first
    if args.iter().any(|a| a == "--help" || a == "-h") {
        return Err("loct lint - Structural lint and policy checks

USAGE:
    loct lint [OPTIONS] [PATHS...]

OPTIONS:
    --policy <PATH>  Declarative graph policy file (default: .loctree/policy.toml)
    --entrypoints    Validate entrypoint files exist and are properly configured
    --fail           Exit with code 1 if any violations found (CI mode)
    --sarif          Output in SARIF format (GitHub Code Scanning compatible)
    --tauri          Enable Tauri-specific contract checks (commands, events)
    --no-duplicates  Hide duplicate export sections in CLI output
    --no-dynamic-imports Hide dynamic import sections in CLI output
    --help, -h       Show this help message

EXAMPLES:
    loct lint
    loct lint --fail
    loct lint --policy .loctree/policy.toml --fail --sarif"
            .to_string());
    }

    let mut opts = LintOptions::default();
    let mut i = 0;

    while i < args.len() {
        let arg = &args[i];
        match arg.as_str() {
            "--policy" => {
                set_path_once(&mut opts.policy, arg, args.get(i + 1))?;
                i += 2;
            }
            value if value.starts_with("--policy=") => {
                let raw = value.trim_start_matches("--policy=");
                if raw.is_empty() {
                    return Err("--policy requires a file path".to_string());
                }
                if opts.policy.is_some() {
                    return Err("--policy cannot be specified more than once".to_string());
                }
                opts.policy = Some(PathBuf::from(raw));
                i += 1;
            }
            "--entrypoints" => {
                opts.entrypoints = true;
                i += 1;
            }
            "--fail" => {
                opts.fail = true;
                i += 1;
            }
            "--sarif" => {
                opts.sarif = true;
                i += 1;
            }
            "--tauri" => {
                opts.tauri = true;
                i += 1;
            }
            "--deep" | "--ts" | "--react" | "--memory" => {
                return Err(format!(
                    "Option '{}' was removed in 0.17; generic JS/TS linting is delegated to oxlint (and clippy for Rust).",
                    arg
                ));
            }
            "--no-duplicates" => {
                opts.suppress_duplicates = true;
                i += 1;
            }
            "--no-dynamic-imports" => {
                opts.suppress_dynamic = true;
                i += 1;
            }
            _ if !arg.starts_with('-') => {
                opts.roots.push(PathBuf::from(arg));
                i += 1;
            }
            _ => {
                return Err(format!("Unknown option '{}' for 'lint' command.", arg));
            }
        }
    }

    if opts.roots.is_empty() {
        opts.roots.push(PathBuf::from("."));
    }

    Ok(Command::Lint(opts))
}

/// Parse `loct pipelines [options]` command - pipeline summary.
pub(super) fn parse_pipelines_command(args: &[String]) -> Result<Command, String> {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        return Err("loct pipelines - Pipeline summary (events/commands/risks)

USAGE:
    loct pipelines [PATHS...]

OPTIONS:
    --help, -h   Show this help message

EXAMPLES:
    loct pipelines
    loct pipelines ."
            .to_string());
    }

    let mut opts = PipelinesOptions::default();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        match arg.as_str() {
            "--roots" => {
                let value = args.get(i + 1).ok_or_else(|| {
                    "--roots requires a comma-separated list of directories".to_string()
                })?;
                for piece in value.split(',') {
                    let trimmed = piece.trim();
                    if !trimmed.is_empty() {
                        opts.roots.push(PathBuf::from(trimmed));
                    }
                }
                i += 2;
            }
            _ if arg.starts_with("--roots=") => {
                let value = arg.trim_start_matches("--roots=");
                for piece in value.split(',') {
                    let trimmed = piece.trim();
                    if !trimmed.is_empty() {
                        opts.roots.push(PathBuf::from(trimmed));
                    }
                }
                i += 1;
            }
            _ if !arg.starts_with('-') => {
                opts.roots.push(PathBuf::from(arg));
                i += 1;
            }
            _ => {
                return Err(format!("Unknown option '{}' for 'pipelines' command.", arg));
            }
        }
    }

    if opts.roots.is_empty() {
        opts.roots.push(PathBuf::from("."));
    }

    Ok(Command::Pipelines(opts))
}

/// Parse `loct insights [options]` command - AI insights.
pub(super) fn parse_insights_command(args: &[String]) -> Result<Command, String> {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        return Err("loct insights - AI insights summary

USAGE:
    loct insights [PATHS...]

OPTIONS:
    --help, -h   Show this help message

EXAMPLES:
    loct insights
    loct insights ."
            .to_string());
    }

    let mut opts = InsightsOptions::default();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        match arg.as_str() {
            "--roots" => {
                let value = args.get(i + 1).ok_or_else(|| {
                    "--roots requires a comma-separated list of directories".to_string()
                })?;
                for piece in value.split(',') {
                    let trimmed = piece.trim();
                    if !trimmed.is_empty() {
                        opts.roots.push(PathBuf::from(trimmed));
                    }
                }
                i += 2;
            }
            _ if arg.starts_with("--roots=") => {
                let value = arg.trim_start_matches("--roots=");
                for piece in value.split(',') {
                    let trimmed = piece.trim();
                    if !trimmed.is_empty() {
                        opts.roots.push(PathBuf::from(trimmed));
                    }
                }
                i += 1;
            }
            _ if !arg.starts_with('-') => {
                opts.roots.push(PathBuf::from(arg));
                i += 1;
            }
            _ => {
                return Err(format!("Unknown option '{}' for 'insights' command.", arg));
            }
        }
    }

    if opts.roots.is_empty() {
        opts.roots.push(PathBuf::from("."));
    }

    Ok(Command::Insights(opts))
}

/// Parse `loct manifests [options]` command - manifest summaries.
pub(super) fn parse_manifests_command(args: &[String]) -> Result<Command, String> {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        return Err("loct manifests - Manifest summaries

USAGE:
    loct manifests [PATHS...]

OPTIONS:
    --help, -h   Show this help message

EXAMPLES:
    loct manifests
    loct manifests ."
            .to_string());
    }

    let mut opts = ManifestsOptions::default();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        match arg.as_str() {
            "--roots" => {
                let value = args.get(i + 1).ok_or_else(|| {
                    "--roots requires a comma-separated list of directories".to_string()
                })?;
                for piece in value.split(',') {
                    let trimmed = piece.trim();
                    if !trimmed.is_empty() {
                        opts.roots.push(PathBuf::from(trimmed));
                    }
                }
                i += 2;
            }
            _ if arg.starts_with("--roots=") => {
                let value = arg.trim_start_matches("--roots=");
                for piece in value.split(',') {
                    let trimmed = piece.trim();
                    if !trimmed.is_empty() {
                        opts.roots.push(PathBuf::from(trimmed));
                    }
                }
                i += 1;
            }
            _ if !arg.starts_with('-') => {
                opts.roots.push(PathBuf::from(arg));
                i += 1;
            }
            _ => {
                return Err(format!("Unknown option '{}' for 'manifests' command.", arg));
            }
        }
    }

    if opts.roots.is_empty() {
        opts.roots.push(PathBuf::from("."));
    }

    Ok(Command::Manifests(opts))
}

/// Parse `loct findings [options]` command - emit bounded findings text or JSON.
pub(super) fn parse_findings_command(args: &[String]) -> Result<Command, String> {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        return Err("loct findings - Emit bounded findings text or JSON

USAGE:
    loct findings [OPTIONS] [PATHS...]

DESCRIPTION:
    Prints a bounded (<4 KB) human-readable findings view by default.
    Pass --json for the full canonical findings.json payload, or --summary
    for compact health score + counts JSON.

OPTIONS:
    --summary                Emit health score + counts JSON only
    --root, --project <PATH> Project root (alias pair; default: current directory)
    --json                   Emit the full canonical findings artifact as JSON
    --help, -h               Show this help message

ARGUMENTS:
    [PATHS...]         Root directories to analyze (default: current directory)

EXAMPLES:
    loct findings
    loct findings --summary
    loct findings --project /path/to/repo --summary
    loct findings --json . | jq '.dead_parrots | length'"
            .to_string());
    }

    let mut opts = FindingsOptions::default();
    let mut i = 0;

    while i < args.len() {
        let arg = &args[i];
        match arg.as_str() {
            "--summary" => {
                opts.summary = true;
                i += 1;
            }
            "--root" | "--project" => {
                let flag = arg.as_str();
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| format!("{flag} requires a path"))?;
                opts.roots.push(PathBuf::from(value));
                i += 2;
            }
            _ if !arg.starts_with('-') => {
                opts.roots.push(PathBuf::from(arg));
                i += 1;
            }
            _ => {
                return Err(format!("Unknown option '{}' for 'findings' command.", arg));
            }
        }
    }

    if opts.roots.is_empty() {
        opts.roots.push(PathBuf::from("."));
    }

    Ok(Command::Findings(opts))
}

/// Parse `loct report [options]` command - generate HTML report + cached artifacts.
pub(super) fn parse_report_command(args: &[String]) -> Result<Command, String> {
    // Check for help flag first
    if args.iter().any(|a| a == "--help" || a == "-h") {
        return Err("loct report - Generate HTML report + cached artifacts

USAGE:
    loct report [OPTIONS] [PATHS...]

DESCRIPTION:
    Runs full analysis and writes the full HTML report plus cached artifacts
    such as findings.json, agent.json, analysis.json, and report.sarif.

OPTIONS:
    --output, -o <FILE>  Write HTML report to file (default: auto-generate name)
    --serve              Start HTTP server to view report
    --port <PORT>        Server port (default: 8080, with --serve)
    --editor <EDITOR>    Editor for click-to-open (code, cursor, windsurf, jetbrains)
    --help, -h           Show this help message

EXAMPLES:
    loct report
    loct report --output report.html
    loct report --serve"
            .to_string());
    }

    let mut opts = ReportOptions::default();
    let mut i = 0;

    while i < args.len() {
        let arg = &args[i];
        match arg.as_str() {
            "--format" => {
                return Err(
                    "`loct report --format` is not supported. `loct report` writes HTML plus cached artifacts; use `loct findings` or the saved JSON artifacts for machine-readable output.".to_string(),
                );
            }
            "--output" | "-o" => {
                set_path_once(&mut opts.output, &args[i], args.get(i + 1))?;
                i += 2;
            }
            "--serve" => {
                opts.serve = true;
                i += 1;
            }
            "--port" => {
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| "--port requires a number".to_string())?;
                opts.port = Some(value.parse().map_err(|_| "--port requires a number")?);
                i += 2;
            }
            "--editor" => {
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| "--editor requires a value".to_string())?;
                opts.editor = Some(value.clone());
                i += 2;
            }
            _ if !arg.starts_with('-') => {
                opts.roots.push(PathBuf::from(arg));
                i += 1;
            }
            _ => {
                return Err(format!("Unknown option '{}' for 'report' command.", arg));
            }
        }
    }

    if opts.roots.is_empty() {
        opts.roots.push(PathBuf::from("."));
    }

    Ok(Command::Report(opts))
}

/// Parse `loct diff [options]` command - compare snapshots.
pub(super) fn parse_diff_command(args: &[String]) -> Result<Command, String> {
    // Check for help flag first
    if args.iter().any(|a| a == "--help" || a == "-h") {
        return Err("loct diff - Compare snapshots between branches/commits

USAGE:
    loct diff --since <SNAPSHOT> [--to <SNAPSHOT>] [OPTIONS]
    loct diff <SNAPSHOT1> [SNAPSHOT2]

OPTIONS:
    --since <SNAPSHOT>    Base snapshot to compare from (required)
    --to <SNAPSHOT>       Target snapshot to compare to (default: current working tree)
    --auto-scan-base      Export the --since ref tree and scan it (no git worktree)
    --changed-files       Show only the changed-file summary for <ref>..HEAD
    --with-aicx                         Attach corroborated AICX decision memory
    --aicx-project <owner/repo>          Override snapshot AICX project identity
    --jsonl               Output in JSONL format (one change per line)
    --problems-only       Show only regressions (new dead code, new cycles)
    --include-artifacts   Disable the artifact fence (include exports from
                          generated/vendored files in the diff)
    --help, -h            Show this help message

EXAMPLES:
    loct diff --since main
    loct diff --since HEAD~1"
            .to_string());
    }

    let mut opts = DiffOptions::default();
    let mut i = 0;

    while i < args.len() {
        let arg = &args[i];
        match arg.as_str() {
            "--with-aicx" => {
                opts.with_aicx = true;
                i += 1;
            }
            "--aicx-project" => {
                let value = args
                    .get(i + 1)
                    .filter(|value| !value.starts_with('-') && !value.trim().is_empty())
                    .ok_or_else(|| "--aicx-project requires owner/repo".to_string())?;
                opts.aicx_project = Some(value.clone());
                i += 2;
            }
            "--semantic" => {
                return Err("--semantic is not an AICX alias; use --with-aicx".to_string());
            }
            "--since" => {
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| "--since requires a snapshot ID or path".to_string())?;
                opts.since = Some(value.clone());
                i += 2;
            }
            "--to" => {
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| "--to requires a snapshot ID or path".to_string())?;
                opts.to = Some(value.clone());
                i += 2;
            }
            "--auto-scan-base" => {
                opts.auto_scan_base = true;
                i += 1;
            }
            "--changed-files" => {
                opts.changed_files = true;
                i += 1;
            }
            "--jsonl" => {
                opts.jsonl = true;
                i += 1;
            }
            "--problems-only" => {
                opts.problems_only = true;
                i += 1;
            }
            "--include-artifacts" => {
                opts.include_artifacts = true;
                i += 1;
            }
            _ if !arg.starts_with('-') => {
                // First positional arg is --since value
                if opts.since.is_none() {
                    opts.since = Some(arg.clone());
                } else if opts.to.is_none() {
                    opts.to = Some(arg.clone());
                } else {
                    return Err(format!(
                        "Unexpected argument '{}'. diff takes at most two snapshot IDs.",
                        arg
                    ));
                }
                i += 1;
            }
            _ => {
                return Err(format!("Unknown option '{}' for 'diff' command.", arg));
            }
        }
    }

    if opts.since.is_none() {
        return Err(
            "'diff' command requires a snapshot ID to compare from.\nUsage: loct diff --since <snapshot-id> [--to <snapshot-id>]"
                .to_string(),
        );
    }

    if opts.with_aicx && (opts.changed_files || opts.problems_only) {
        return Err(
            "--with-aicx requires full diff output; omit --changed-files/--problems-only"
                .to_string(),
        );
    }

    Ok(Command::Diff(opts))
}

/// Parse `loct suppressions [OPTIONS] [ROOT]` — source-side silencer inventory.
///
/// Literal-only detection wrapper. See
/// `loctree::analyzer::suppression_inventory` module docs for the tier
/// boundary (semantic enrichment lives in paid-tier Wave 7+, NOT here).
pub(super) fn parse_suppressions_command(args: &[String]) -> Result<Command, String> {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        return Err(
            crate::cli::command::Command::format_command_help("suppressions")
                .unwrap_or("loct suppressions - help unavailable")
                .to_string(),
        );
    }

    let mut opts = SuppressionsOptions::default();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        match arg.as_str() {
            "--type" => {
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| "--type requires a kind token".to_string())?;
                opts.kinds.push(value.clone());
                i += 2;
            }
            _ if arg.starts_with("--type=") => {
                let value = arg.trim_start_matches("--type=");
                opts.kinds.push(value.to_string());
                i += 1;
            }
            "--summary" => {
                opts.summary = true;
                i += 1;
            }
            "--json" => {
                opts.json = true;
                i += 1;
            }
            "--include-fixtures" => {
                opts.include_fixtures = true;
                i += 1;
            }
            "--no-fixtures" => {
                // Default; accept for ergonomic parity with the explicit flag.
                opts.include_fixtures = false;
                i += 1;
            }
            "--since" => {
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| "--since requires a git ref".to_string())?;
                opts.since = Some(value.clone());
                i += 2;
            }
            _ if arg.starts_with("--since=") => {
                opts.since = Some(arg.trim_start_matches("--since=").to_string());
                i += 1;
            }
            "--fail-on" => {
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| "--fail-on requires a rule".to_string())?;
                opts.fail_on.push(value.clone());
                i += 2;
            }
            _ if arg.starts_with("--fail-on=") => {
                opts.fail_on
                    .push(arg.trim_start_matches("--fail-on=").to_string());
                i += 1;
            }
            "--prod" => {
                opts.prod_only = true;
                i += 1;
            }
            "--test" => {
                opts.test_only = true;
                i += 1;
            }
            "--missing-reason" => {
                opts.missing_reason_only = true;
                i += 1;
            }
            _ if !arg.starts_with('-') => {
                if opts.root.is_none() {
                    opts.root = Some(std::path::PathBuf::from(arg));
                } else {
                    return Err(format!(
                        "Unexpected positional '{}'. `suppressions` takes at most one ROOT.",
                        arg
                    ));
                }
                i += 1;
            }
            _ => {
                return Err(format!(
                    "Unknown option '{}' for 'suppressions' command.",
                    arg
                ));
            }
        }
    }

    Ok(Command::Suppressions(opts))
}

/// Parse jq-style query command (e.g., `loct '.metadata'`).
pub(super) fn parse_jq_query_command(
    args: &[String],
    global: &GlobalOptions,
) -> Result<ParsedCommand, String> {
    if args.is_empty() {
        return Err("jq query requires a filter expression".to_string());
    }

    let mut opts = JqQueryOptions::default();

    // First arg should be the filter
    let mut i = if is_jq_filter(&args[0]) {
        opts.filter = args[0].clone();
        1
    } else {
        return Err(format!("Expected jq filter expression, got: '{}'", args[0]));
    };

    // Parse remaining jq-specific flags
    while i < args.len() {
        let arg = &args[i];
        match arg.as_str() {
            "-r" | "--raw-output" => {
                opts.raw_output = true;
                i += 1;
            }
            "-c" | "--compact-output" => {
                opts.compact_output = true;
                i += 1;
            }
            "-e" | "--exit-status" => {
                opts.exit_status = true;
                i += 1;
            }
            "--arg" => {
                let name = args
                    .get(i + 1)
                    .ok_or_else(|| "--arg requires a name and value".to_string())?;
                let value = args
                    .get(i + 2)
                    .ok_or_else(|| "--arg requires a name and value".to_string())?;
                opts.string_args.push((name.clone(), value.clone()));
                i += 3;
            }
            "--argjson" => {
                let name = args
                    .get(i + 1)
                    .ok_or_else(|| "--argjson requires a name and JSON value".to_string())?;
                let json_value = args
                    .get(i + 2)
                    .ok_or_else(|| "--argjson requires a name and JSON value".to_string())?;
                opts.json_args.push((name.clone(), json_value.clone()));
                i += 3;
            }
            "--snapshot" => {
                set_path_once(&mut opts.snapshot_path, &args[i], args.get(i + 1))?;
                i += 2;
            }
            "--artifact" => {
                let name = args.get(i + 1).ok_or_else(|| {
                    format!(
                        "--artifact requires an artifact name ({})",
                        crate::cli::dispatch::handlers::query::QUERYABLE_ARTIFACTS.join(", ")
                    )
                })?;
                if !crate::cli::dispatch::handlers::query::QUERYABLE_ARTIFACTS
                    .contains(&name.as_str())
                {
                    return Err(format!(
                        "unknown artifact '{}' — available: {}",
                        name,
                        crate::cli::dispatch::handlers::query::QUERYABLE_ARTIFACTS.join(", ")
                    ));
                }
                opts.artifact = Some(name.clone());
                i += 2;
            }
            "--help" | "-h" => {
                return Ok(ParsedCommand::new(
                    Command::Help(HelpOptions {
                        command: Some("jq".to_string()),
                        ..Default::default()
                    }),
                    global.clone(),
                ));
            }
            _ => {
                return Err(format!("Unknown option '{}' for jq query mode", arg));
            }
        }
    }

    Ok(ParsedCommand::new(Command::JqQuery(opts), global.clone()))
}

// ============================================================================
// Tests
// ============================================================================

pub(super) fn parse_history_command(args: &[String]) -> Result<Command, String> {
    let mut opts = crate::cli::command::HistoryOptions::default();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--at" => opts.at = args.next().ok_or("--at requires a Git revision")?.clone(),
            "--limit" => {
                opts.limit = args
                    .next()
                    .ok_or("--limit requires a number")?
                    .parse()
                    .map_err(|_| "--limit must be 1..1000")?;
                if !(1..=1000).contains(&opts.limit) {
                    return Err("--limit must be 1..1000".to_owned());
                }
            }
            "--help" | "-h" => {
                return Ok(Command::Help(HelpOptions {
                    command: Some("history".to_owned()),
                    ..Default::default()
                }));
            }
            value if value.starts_with('-') => {
                return Err(format!("Unknown history option: {value}"));
            }
            value if opts.file.is_none() => opts.file = Some(value.to_owned()),
            value => return Err(format!("Unexpected history argument: {value}")),
        }
    }
    Ok(Command::History(opts))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_info_help_matches_catalog() {
        let err = parse_info_command(&["--help".into()]).unwrap_err();
        let catalog = Command::format_command_help("info").expect("info help");
        assert_eq!(err, catalog);
        assert!(catalog.contains("common freshness authority"));
    }

    #[test]
    fn test_parse_info_command() {
        let args = vec!["src/".into()];
        let result = parse_info_command(&args).unwrap();
        if let Command::Info(opts) = result {
            assert_eq!(opts.root, Some(PathBuf::from("src/")));
        } else {
            panic!("Expected Info command");
        }
    }

    #[test]
    fn test_parse_lint_command() {
        let args = vec!["--fail".into(), "--tauri".into()];
        let result = parse_lint_command(&args).unwrap();
        if let Command::Lint(opts) = result {
            assert!(opts.fail);
            assert!(opts.tauri);
        } else {
            panic!("Expected Lint command");
        }
    }

    #[test]
    fn test_parse_report_command() {
        let args = vec!["--serve".into(), "--port".into(), "9000".into()];
        let result = parse_report_command(&args).unwrap();
        if let Command::Report(opts) = result {
            assert!(opts.serve);
            assert_eq!(opts.port, Some(9000));
        } else {
            panic!("Expected Report command");
        }
    }

    #[test]
    fn test_parse_report_command_rejects_format_flag() {
        let args = vec!["--format".into(), "json".into()];
        let err = parse_report_command(&args).expect_err("report should reject --format");
        assert!(err.contains("loct findings"));
    }

    #[test]
    fn test_parse_findings_command() {
        let args = vec!["--summary".into(), "src/".into()];
        let result = parse_findings_command(&args).unwrap();
        if let Command::Findings(opts) = result {
            assert!(opts.summary);
            assert_eq!(opts.roots, vec![PathBuf::from("src/")]);
        } else {
            panic!("Expected Findings command");
        }
    }

    #[test]
    fn test_parse_findings_command_accepts_project_alias() {
        for flag in ["--project", "--root"] {
            let args = vec![flag.into(), "/tmp/repo".into(), "--summary".into()];
            let result = parse_findings_command(&args).unwrap();
            if let Command::Findings(opts) = result {
                assert!(opts.summary, "{flag}");
                assert_eq!(opts.roots, vec![PathBuf::from("/tmp/repo")], "{flag}");
            } else {
                panic!("Expected Findings command for {flag}");
            }
        }
    }

    #[test]
    fn test_parse_diff_command() {
        let args = vec!["--since".into(), "main".into()];
        let result = parse_diff_command(&args).unwrap();
        if let Command::Diff(opts) = result {
            assert_eq!(opts.since, Some("main".into()));
        } else {
            panic!("Expected Diff command");
        }
    }

    #[test]
    fn test_parse_diff_changed_files_flag() {
        let args = vec!["--since".into(), "main".into(), "--changed-files".into()];
        let result = parse_diff_command(&args).unwrap();
        if let Command::Diff(opts) = result {
            assert_eq!(opts.since, Some("main".into()));
            assert!(opts.changed_files);
        } else {
            panic!("Expected Diff command");
        }
    }

    #[test]
    fn test_parse_jq_query_basic() {
        let global = GlobalOptions::default();
        let args = vec![".metadata".into()];
        let result = parse_jq_query_command(&args, &global).unwrap();
        if let Command::JqQuery(opts) = result.command {
            assert_eq!(opts.filter, ".metadata");
            assert!(!opts.raw_output);
            assert!(!opts.compact_output);
        } else {
            panic!("Expected JqQuery command");
        }
    }

    #[test]
    fn test_parse_jq_query_with_flags() {
        let global = GlobalOptions::default();
        let args = vec![".files[]".into(), "-r".into(), "-c".into()];
        let result = parse_jq_query_command(&args, &global).unwrap();
        if let Command::JqQuery(opts) = result.command {
            assert_eq!(opts.filter, ".files[]");
            assert!(opts.raw_output);
            assert!(opts.compact_output);
        } else {
            panic!("Expected JqQuery command");
        }
    }

    #[test]
    fn test_parse_jq_query_with_snapshot() {
        let global = GlobalOptions::default();
        let args = vec![
            ".metadata".into(),
            "--snapshot".into(),
            ".loctree/snap.json".into(),
        ];
        let result = parse_jq_query_command(&args, &global).unwrap();
        if let Command::JqQuery(opts) = result.command {
            assert_eq!(
                opts.snapshot_path,
                Some(PathBuf::from(".loctree/snap.json"))
            );
        } else {
            panic!("Expected JqQuery command");
        }
    }
}
