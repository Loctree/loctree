//! Band 2 regression suite: no crowd bomb in `audit`, honest `audit` /
//! `findings`, one canonical barrel-twin pick, bounded stdout, calibrated
//! `dist`.
//!
//! Two layers, on purpose:
//!
//! * **Library tests** call the public builders directly (crowd bounding, the
//!   audit report, the twin selector, the byte budget). They are deterministic
//!   and need no process.
//! * **CLI tests** run the real `loct` binary on tiny TempDir fixtures and
//!   assert on the text/JSON a user would actually see.
//!
//! Flags that live in `cli/parser/**` (`--all`, `--full-crowds`) are not
//! exercised here: that parser belongs to another band.

use assert_cmd::Command;
use loctree::analysis_reports::audit_json_report;
use loctree::analyzer::audit_report::{
    AuditFindings, ReportProvenance, audit_breakdown, dead_exports_line, generate_markdown_report,
    health_scope_line,
};
use loctree::analyzer::dead_parrots::DeadExport;
use loctree::analyzer::health_inputs::{AUDIT_BASIS, STRUCTURAL_BASIS};
use loctree::analyzer::twins::{TwinLocation, choose_canonical_twin_index, is_barrel_file_path};
use loctree::output_budget::{
    TEXT_HARD_BYTES, TEXT_SOFT_BYTES, cap, cap_to, inline_top, more_tail,
};
use serde_json::Value;
use std::fs;
use std::path::Path;

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

fn loct(root: &Path, cache: &Path) -> Command {
    let mut command = Command::cargo_bin("loct").expect("loct binary");
    command
        .current_dir(root)
        .env("LOCT_CACHE_DIR", cache)
        .env("LOCT_OPEN_BROWSER", "0")
        .env("NO_COLOR", "1")
        // Fixtures live in TMPDIR, outside any git checkout.
        .env(loctree::snapshot::LOCT_ALLOW_NON_GIT_ROOT_ENV, "1");
    command
}

fn run_ok(root: &Path, cache: &Path, args: &[&str]) -> std::process::Output {
    let output = loct(root, cache).args(args).output().expect("run loct");
    assert!(
        output.status.success(),
        "`loct {}` failed:\nstdout: {}\nstderr: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn stdout_text(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stdout_json(output: &std::process::Output, what: &str) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "{what} must emit JSON ({error}); stdout={}",
            String::from_utf8_lossy(&output.stdout)
        )
    })
}

fn write(root: &Path, relative: &str, content: &str) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().expect("parent")).expect("create dirs");
    fs::write(path, content).expect("write fixture file");
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).expect("create destination");
    for entry in fs::read_dir(from).expect("read fixture dir") {
        let entry = entry.expect("dir entry");
        let target = to.join(entry.file_name());
        if entry.file_type().expect("file type").is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).expect("copy fixture file");
        }
    }
}

fn dead_export(symbol: &str, confidence: &str) -> DeadExport {
    DeadExport {
        file: format!("src/{symbol}.ts"),
        symbol: symbol.to_string(),
        line: Some(1),
        confidence: confidence.to_string(),
        reason: "unused export".to_string(),
        open_url: None,
        is_test: false,
        action: "delete_candidate".to_string(),
        entrypoint: false,
    }
}

// ---------------------------------------------------------------------------
// Cut 1 - crowds removed in 0.17 (D1-B)
// ---------------------------------------------------------------------------

#[test]
fn audit_json_omits_removed_crowds_field() {
    let report = audit_json_report(&AuditFindings::default(), None);
    assert!(
        report.get("crowds").is_none(),
        "D1-B: removed crowds field must not appear in audit JSON: {report}"
    );
    assert!(
        serde_json::to_vec(&report).expect("serialize").len() < 5 * 1024 * 1024,
        "audit --json must stay far below the 5 MB budget"
    );
}

#[test]
fn audit_cli_json_has_no_crowd_clusters_even_when_names_cluster() {
    let project = tempfile::tempdir().expect("project");
    let cache = tempfile::tempdir().expect("cache");
    for index in 0..12 {
        write(
            project.path(),
            &format!("src/messageThing{index}.ts"),
            &format!("export function messageHandler{index}() {{ return {index}; }}\n"),
        );
    }

    let output = run_ok(project.path(), cache.path(), &["audit", "--json"]);
    assert!(output.stdout.len() < 5 * 1024 * 1024);
    let audit = stdout_json(&output, "audit --json");
    assert!(audit.get("crowds").is_none(), "{audit}");
}

// ---------------------------------------------------------------------------
// Cut 2 - honest audit / findings / canonical twin
// ---------------------------------------------------------------------------

fn provenance(root: &str) -> ReportProvenance {
    ReportProvenance {
        version: "0.16.0+gtest".to_string(),
        generated_at: "2026-12-15T08:15:50.045811123Z".to_string(),
        root: root.to_string(),
        git_commit: Some("33c54ef89c835e069db08114e5edf212208c7063".to_string()),
        repo_name: Some("loctree-suite".to_string()),
        git_branch: Some("develop".to_string()),
    }
}

#[test]
fn audit_report_header_has_repo_name_branch_short_sha_and_readable_utc_time() {
    let findings = AuditFindings {
        provenance: Some(provenance(".")),
        ..AuditFindings::default()
    };
    let report = generate_markdown_report(&findings, None);
    let header = report
        .lines()
        .find(|line| line.contains("Generated by loctree"))
        .expect("header line");

    assert!(header.contains("`loctree-suite`"), "{header}");
    assert!(header.contains("branch `develop` @ 33c54ef8"), "{header}");
    assert!(header.contains("2026-12-15T08:15:50Z"), "{header}");
    assert!(
        !header.contains("045811123"),
        "raw nanoseconds must not leak: {header}"
    );
    assert!(
        !header.contains("`.`"),
        "the CLI default root `.` is not a repository name: {header}"
    );
}

#[test]
fn audit_report_header_falls_back_to_the_root_directory_name() {
    let mut p = provenance("/work/some-project");
    p.repo_name = None;
    p.git_branch = None;
    let report = generate_markdown_report(
        &AuditFindings {
            provenance: Some(p),
            ..AuditFindings::default()
        },
        None,
    );
    let header = report
        .lines()
        .find(|line| line.contains("Generated by loctree"))
        .expect("header line");
    assert!(header.contains("`some-project`"), "{header}");
    assert!(
        !header.contains("/work/"),
        "no absolute path leak: {header}"
    );
    assert!(header.contains("commit 33c54ef8"), "{header}");
}

#[test]
fn audit_report_breaks_actionable_findings_into_named_categories() {
    let findings = AuditFindings {
        dead_exports: vec![
            dead_export("a", "high"),
            dead_export("b", "high"),
            dead_export("c", "low"),
            dead_export("d", "low"),
            dead_export("e", "low"),
        ],
        ..AuditFindings::default()
    };
    let breakdown = audit_breakdown(&findings);
    assert_eq!(breakdown.dead_high, 2);
    assert_eq!(breakdown.dead_unscored, 3);
    assert_eq!(breakdown.actionable(), 2);
    assert_eq!(breakdown.describe(), "2 dead exports (high)");

    let report = generate_markdown_report(&findings, None);
    assert!(report.contains("| Actionable findings | 2 |"), "{report}");
    assert!(
        report.contains("| Dead exports (all tiers) | 2 high + 3 low (5 total) |"),
        "{report}"
    );
    assert!(
        report.contains("_Actionable breakdown: 2 dead exports (high)._"),
        "{report}"
    );
}

#[test]
fn audit_text_shows_high_plus_low_and_names_the_health_scope() {
    let mut dead = Vec::new();
    for index in 0..7 {
        dead.push(dead_export(&format!("high{index}"), "high"));
    }
    for index in 0..20 {
        dead.push(dead_export(&format!("low{index}"), "low"));
    }
    let findings = AuditFindings {
        dead_exports: dead,
        ..AuditFindings::default()
    };

    assert_eq!(
        dead_exports_line(&findings),
        "Dead exports: 7 high + 20 low (27 total)"
    );
    let scope = health_scope_line();
    assert!(scope.contains(AUDIT_BASIS), "{scope}");
    assert!(scope.contains(STRUCTURAL_BASIS), "{scope}");
    assert!(scope.contains("not comparable"), "{scope}");
}

#[test]
fn audit_cli_text_prints_both_dead_tiers_and_the_scope_line() {
    let project = tempfile::tempdir().expect("project");
    let cache = tempfile::tempdir().expect("cache");
    for index in 0..5 {
        write(
            project.path(),
            &format!("src/orphan{index}.ts"),
            &format!("export function unusedExport{index}() {{ return {index}; }}\n"),
        );
    }

    let output = run_ok(project.path(), cache.path(), &["audit", "--no-open"]);
    let text = stdout_text(&output);
    let dead_line = regex::Regex::new(r"Dead exports: \d+ high \+ \d+ low \(\d+ total\)")
        .expect("regex")
        .find(&text);
    assert!(dead_line.is_some(), "missing dead-export tiers:\n{text}");
    assert!(text.contains("Health scope:"), "{text}");
    assert!(text.contains("Actionable:"), "{text}");
}

#[test]
fn findings_default_is_a_short_text_view_and_json_is_unchanged() {
    let project = tempfile::tempdir().expect("project");
    let cache = tempfile::tempdir().expect("cache");
    for index in 0..60 {
        write(
            project.path(),
            &format!("src/mod{index:02}.ts"),
            &format!("export function neverImported{index}() {{ return {index}; }}\n"),
        );
    }

    let text_output = run_ok(project.path(), cache.path(), &["findings"]);
    let text = stdout_text(&text_output);
    assert!(
        text_output.stdout.len() < 4096,
        "default findings view must stay under 4 KB, got {} bytes:\n{text}",
        text_output.stdout.len()
    );
    assert!(
        !text.trim_start().starts_with('{'),
        "default view is text, not JSON:\n{text}"
    );
    assert!(text.contains("Counts"), "{text}");
    assert!(
        text.contains("loct findings --json"),
        "names the full roster: {text}"
    );

    let json_output = run_ok(project.path(), cache.path(), &["findings", "--json"]);
    let full = stdout_json(&json_output, "findings --json");
    assert!(full["summary"]["files"].as_u64().is_some(), "{full}");
    assert!(full["dead_parrots"].as_array().is_some(), "{full}");
    assert!(
        json_output.stdout.len() > text_output.stdout.len(),
        "the JSON artifact must remain the full roster"
    );

    let summary_output = run_ok(project.path(), cache.path(), &["findings", "--summary"]);
    let summary = stdout_json(&summary_output, "findings --summary");
    assert!(summary["files"].as_u64().is_some(), "{summary}");
}

fn twin_location(path: &str, imports: usize) -> TwinLocation {
    TwinLocation {
        file_path: path.to_string(),
        line: 1,
        kind: "named".to_string(),
        import_count: imports,
        is_canonical: false,
        signature_fingerprint: None,
    }
}

#[test]
fn canonical_twin_selection_never_crowns_a_barrel_over_the_defining_file() {
    // `lifecycleState` canary: consumers import through the barrel, so the
    // barrel carries the import count while the definition has none.
    let locations = vec![
        twin_location("src/features/index.ts", 40),
        twin_location("src/features/lifecycleState.ts", 0),
    ];
    assert_eq!(choose_canonical_twin_index(&locations), Some(1));

    // Order of the input must not matter.
    let reversed: Vec<_> = locations.iter().rev().cloned().collect();
    assert_eq!(choose_canonical_twin_index(&reversed), Some(0));
}

#[test]
fn canonical_twin_selection_is_deterministic_among_real_definitions() {
    let locations = vec![
        twin_location("src/zzz/long/path/state.ts", 3),
        twin_location("src/b/state.ts", 3),
        twin_location("src/a/state.ts", 3),
    ];
    // Same imports: shortest path, then alphabetical -> src/a/state.ts.
    assert_eq!(choose_canonical_twin_index(&locations), Some(2));
    // More imports beat path length.
    let mut with_hub = locations.clone();
    with_hub[0].import_count = 9;
    assert_eq!(choose_canonical_twin_index(&with_hub), Some(0));
    assert_eq!(choose_canonical_twin_index(&[]), None);
}

#[test]
fn barrel_path_predicate_matches_module_aggregators_only() {
    for barrel in [
        "src/index.ts",
        "src/ui/index.tsx",
        "crate/src/mod.rs",
        "crate/src/lib.rs",
        "pkg/__init__.py",
    ] {
        assert!(is_barrel_file_path(barrel), "{barrel}");
    }
    for definition in [
        "src/model.rs",
        "src/reindex.ts",
        "src/indexer.ts",
        "src/init.py",
    ] {
        assert!(!is_barrel_file_path(definition), "{definition}");
    }
}

#[test]
fn audit_cli_does_not_report_a_barrel_consumed_definition_as_half_dead() {
    let project = tempfile::tempdir().expect("project");
    let cache = tempfile::tempdir().expect("cache");
    write(
        project.path(),
        "src/lifecycle/state.ts",
        "export function lifecycleState() { return 'idle'; }\n",
    );
    write(
        project.path(),
        "src/facade/index.ts",
        "export function lifecycleState() { return 'idle'; }\n",
    );
    write(
        project.path(),
        "src/app.ts",
        "import { lifecycleState } from './facade';\nexport const current = lifecycleState();\n",
    );

    let output = run_ok(project.path(), cache.path(), &["audit", "--json"]);
    let audit = stdout_json(&output, "audit --json");
    let shadows = audit["shadow_exports"]["items"]
        .as_array()
        .expect("shadow export items");
    assert!(
        !shadows.iter().any(|item| item["name"] == "lifecycleState"),
        "a symbol reached through an imported barrel is live, not 1/2 dead: {shadows:?}"
    );
}

// ---------------------------------------------------------------------------
// Cut 3 - output budget + caps
// ---------------------------------------------------------------------------

#[test]
fn more_tail_names_exactly_what_was_hidden() {
    assert_eq!(
        more_tail(7, "groups", "pass --all or --limit <N>").as_deref(),
        Some("... (+7 more groups; pass --all or --limit <N>)")
    );
    assert_eq!(more_tail(0, "groups", "pass --all"), None);
}

#[test]
fn inline_top_shows_eight_then_counts_the_rest() {
    let items: Vec<String> = (1..=11).map(|n| format!("file{n}.ts")).collect();
    let rendered = inline_top(&items, 8);
    assert!(rendered.starts_with("file1.ts, file2.ts"), "{rendered}");
    assert!(rendered.ends_with("file8.ts (+3 more)"), "{rendered}");
    assert!(!rendered.contains("file9.ts"), "{rendered}");
    assert_eq!(inline_top(&items[..3], 8), "file1.ts, file2.ts, file3.ts");
}

#[test]
fn cap_leaves_small_text_alone_and_cuts_big_text_on_a_line_boundary() {
    let small = "one\ntwo\n";
    assert_eq!(cap(small), small);

    let big: String = (0..5000)
        .map(|index| format!("line number {index:05} with some padding to take bytes\n"))
        .collect();
    assert!(big.len() > TEXT_HARD_BYTES);
    let capped = cap(&big);
    assert!(capped.len() <= TEXT_HARD_BYTES, "{} bytes", capped.len());
    assert!(capped.len() <= TEXT_SOFT_BYTES + 200);
    let last = capped.lines().last().expect("tail line");
    assert!(last.starts_with("... (+"), "the cut must be named: {last}");
    for line in capped.lines().take(10) {
        assert!(line.starts_with("line number "), "no mid-line cut: {line}");
    }

    // One absurd line is cut on a char boundary, not dropped.
    let giant = "é".repeat(60_000);
    let capped_giant = cap_to(&giant, 1_000, 2_000);
    assert!(capped_giant.len() <= 2_000);
    assert!(capped_giant.starts_with('é'));
}

#[test]
fn twins_default_text_view_is_capped_and_names_the_remainder() {
    let project = tempfile::tempdir().expect("project");
    let cache = tempfile::tempdir().expect("cache");
    let mut left = String::new();
    let mut right = String::new();
    for index in 0..30 {
        left.push_str(&format!(
            "export function dupSymbol{index}() {{ return 1; }}\n"
        ));
        right.push_str(&format!(
            "export function dupSymbol{index}() {{ return 2; }}\n"
        ));
    }
    write(project.path(), "src/left.ts", &left);
    write(project.path(), "src/right.ts", &right);

    let capped = stdout_text(&run_ok(project.path(), cache.path(), &["twins"]));
    let tail =
        regex::Regex::new(r"\(\+\d+ more groups; pass --all or --limit <N>\)").expect("regex");
    assert!(
        tail.is_match(&capped),
        "capped view must name the rest:\n{capped}"
    );
    assert!(capped.len() < TEXT_SOFT_BYTES, "{} bytes", capped.len());

    // An explicit --limit is an explicit page: no default-cap tail.
    let paged = stdout_text(&run_ok(
        project.path(),
        cache.path(),
        &["twins", "--limit", "1000"],
    ));
    assert!(!tail.is_match(&paged), "{paged}");
}

#[test]
fn commands_default_view_hides_healthy_bridges_and_counts_them() {
    let project = tempfile::tempdir().expect("project");
    let cache = tempfile::tempdir().expect("cache");
    copy_dir(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tauri_app"),
        project.path(),
    );

    let text = stdout_text(&run_ok(project.path(), cache.path(), &["commands"]));
    assert!(text.contains("Matched OK:"), "{text}");
    assert!(
        !text.contains("[OK]"),
        "healthy bridges are summarized, not listed:\n{text}"
    );
    assert!(text.len() < 15 * 1024, "{} bytes", text.len());

    // JSON stays the complete roster.
    let json = stdout_json(
        &run_ok(project.path(), cache.path(), &["commands", "--json"]),
        "commands --json",
    );
    assert!(json.as_array().is_some(), "{json}");
}

#[test]
fn focus_caps_consumers_at_eight_with_an_exact_tail() {
    let project = tempfile::tempdir().expect("project");
    let cache = tempfile::tempdir().expect("cache");
    write(
        project.path(),
        "core/hub.ts",
        "export function hub() { return 1; }\n",
    );
    for index in 0..12 {
        write(
            project.path(),
            &format!("app/consumer{index:02}.ts"),
            &format!("import {{ hub }} from '../core/hub';\nexport const v{index} = hub();\n"),
        );
    }

    let text = stdout_text(&run_ok(project.path(), cache.path(), &["focus", "core"]));
    assert!(
        text.contains("(+4 more consumers; pass --json for the full list)"),
        "12 consumers - 8 shown:\n{text}"
    );
    assert!(text.len() < TEXT_SOFT_BYTES);
}

// ---------------------------------------------------------------------------
// Cut 3 - loct dist calibration
// ---------------------------------------------------------------------------

fn dist_fixture() -> (tempfile::TempDir, tempfile::TempDir) {
    let project = tempfile::tempdir().expect("project");
    let cache = tempfile::tempdir().expect("cache");
    write(
        project.path(),
        "src/index.ts",
        "export const entry = Math.random();\n",
    );
    // None of the files below is in the source map: all are absent from the bundle.
    write(
        project.path(),
        "src/dead.ts",
        "export const deadThing = Math.max(4, 0);\n",
    );
    write(
        project.path(),
        "src/errors.ts",
        "export enum NodeErrorCode {\n  EBADF = 1,\n}\n",
    );
    write(
        project.path(),
        "src/version.ts",
        "export const API_VERSION = \"v1\";\n",
    );
    write(
        project.path(),
        "src/types.ts",
        "export type { Foo } from \"./foo\";\nexport type Alias = string;\n",
    );
    write(
        project.path(),
        "src/foo.ts",
        "export interface Foo {\n  id: number;\n}\n",
    );
    write(
        project.path(),
        "dist/main.js.map",
        r#"{"version":3,"file":"main.js","sources":["src/index.ts"],"names":[],"mappings":""}"#,
    );
    (project, cache)
}

fn dist_args<'a>(extra: &[&'a str]) -> Vec<&'a str> {
    let mut args = vec!["dist", "--src", "src/", "--source-map", "dist/"];
    args.extend_from_slice(extra);
    args
}

#[test]
fn dist_downgrades_bundler_inlined_enums_and_literal_consts_to_verify_first() {
    let (project, cache) = dist_fixture();
    let report = stdout_json(
        &run_ok(project.path(), cache.path(), &dist_args(&["--json"])),
        "dist --json",
    );
    let candidates = report["candidates"].as_array().expect("candidates");
    let find = |name: &str| {
        candidates
            .iter()
            .find(|candidate| candidate["name"] == name)
            .unwrap_or_else(|| panic!("candidate {name} missing: {candidates:?}"))
    };

    assert_eq!(find("deadThing")["class"], "dead_in_all_chunks");
    for inlined in ["NodeErrorCode", "API_VERSION"] {
        let candidate = find(inlined);
        assert_eq!(candidate["class"], "verify_first", "{candidate}");
        assert_eq!(candidate["confidence"], "low", "{candidate}");
        let note = candidate["notes"][0].as_str().expect("explanation note");
        assert!(note.starts_with("possible_inlined:"), "{note}");
    }
    assert_eq!(
        report["candidateCounts"]["dead_in_all_chunks"], 1,
        "only the genuinely dead export stays high-confidence dead: {report}"
    );
    let dead: Vec<_> = report["deadExports"]
        .as_array()
        .expect("deadExports")
        .iter()
        .map(|export| export["name"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(dead, vec!["deadThing"]);
}

#[test]
fn dist_keeps_type_only_reexports_out_of_the_bundle_findings() {
    let (project, cache) = dist_fixture();
    let report = stdout_json(
        &run_ok(project.path(), cache.path(), &dist_args(&["--json"])),
        "dist --json",
    );
    assert!(
        report["typeOnlySkipped"].as_u64().is_some(),
        "the informational counter must always be present: {report}"
    );
    let names: Vec<_> = report["candidates"]
        .as_array()
        .expect("candidates")
        .iter()
        .map(|candidate| candidate["name"].as_str().unwrap_or_default().to_string())
        .collect();
    for erased in ["Foo", "Alias"] {
        assert!(
            !names.iter().any(|name| name == erased),
            "type-only export {erased} is erased at compile time, not a bundle finding: {names:?}"
        );
    }
}

#[test]
fn dist_reports_entrypoint_counters_that_add_up() {
    let (project, cache) = dist_fixture();
    let report = stdout_json(
        &run_ok(project.path(), cache.path(), &dist_args(&["--json"])),
        "dist --json",
    );
    let entrypoints = &report["entrypoints"];
    let analyzed = entrypoints["analyzed"].as_u64().expect("analyzed");
    let healthy = entrypoints["healthy"].as_u64().expect("healthy");
    let with_issues = entrypoints["with_issues"].as_u64().expect("with_issues");
    assert_eq!(
        analyzed,
        healthy + with_issues,
        "analyzed = healthy + with_issues, never an off-by-one: {entrypoints}"
    );

    let text = stdout_text(&run_ok(project.path(), cache.path(), &dist_args(&[])));
    assert!(
        text.contains("Entrypoints:") && text.contains("analyzed") && text.contains("healthy"),
        "{text}"
    );
}

#[test]
fn findings_canonical_and_shadow_exports_agree_with_twins_across_barrel_reexports() {
    let project = tempfile::tempdir().expect("project");
    let cache = tempfile::tempdir().expect("cache");
    write(
        project.path(),
        "package.json",
        r#"{"name":"monorepo","private":true,"workspaces":["packages/*"]}"#,
    );
    write(
        project.path(),
        "packages/core/package.json",
        r#"{"name":"@board/core","type":"module","exports":"./dist/index.js"}"#,
    );
    write(
        project.path(),
        "packages/core/src/board.ts",
        "export interface Item { id: string; }\nexport type LifecycleState = 'open' | 'closed';\nexport function lifecycleState(item: Item): LifecycleState { return 'open'; }\n",
    );
    write(
        project.path(),
        "packages/core/src/schema.ts",
        "export const PRIORITIES = ['P0', 'P1'] as const;\n",
    );
    write(
        project.path(),
        "packages/core/src/legacy.ts",
        "export const ZOMBIE_FLAG = 1;\n",
    );
    write(
        project.path(),
        "packages/core/src/index.ts",
        "export { lifecycleState } from './board.js';\nexport { PRIORITIES } from './schema.js';\n",
    );
    write(
        project.path(),
        "packages/core/src/lifecycle.test.ts",
        "import { lifecycleState } from './index.js';\nexport const tested = lifecycleState({ id: 'a' });\n",
    );
    write(
        project.path(),
        "packages/web/client/src/model.ts",
        "export interface Item { id: string; }\nexport type LifecycleState = 'open' | 'closed';\nexport function lifecycleState(item: Item): LifecycleState { return 'open'; }\n",
    );
    write(
        project.path(),
        "packages/web/client/src/view.ts",
        "export const PRIORITIES = ['P0', 'P1'] as const;\nexport const ZOMBIE_FLAG = 1;\n",
    );
    write(
        project.path(),
        "packages/web/client/src/app.ts",
        "import { lifecycleState } from './model.js';\nimport { PRIORITIES, ZOMBIE_FLAG } from './view.js';\nexport const ui = [lifecycleState({ id: 'x' }), PRIORITIES[0], ZOMBIE_FLAG];\n",
    );
    write(
        project.path(),
        "packages/web/src/mcp-adapter.ts",
        "import { PRIORITIES, lifecycleState } from '@board/core';\nexport const server = [lifecycleState({ id: 'y' }), PRIORITIES[0]];\n",
    );

    let twins = stdout_json(
        &run_ok(project.path(), cache.path(), &["twins", "--json"]),
        "twins --json",
    );
    let twin_groups = twins["exact_twins"].as_array().expect("exact_twins array");
    let twin_lifecycle = twin_groups
        .iter()
        .find(|g| g["name"] == "lifecycleState")
        .expect("lifecycleState twin");
    let twin_canonical = twin_lifecycle["locations"]
        .as_array()
        .expect("locations")
        .iter()
        .find(|loc| loc["canonical"] == true)
        .expect("canonical twin loc")["file"]
        .as_str()
        .expect("canonical file path")
        .to_string();
    assert_eq!(twin_canonical, "packages/web/client/src/model.ts");

    let findings = stdout_json(
        &run_ok(project.path(), cache.path(), &["findings", "--json"]),
        "findings --json",
    );
    let dups = findings["duplicates"].as_array().unwrap_or_else(|| {
        panic!("expected duplicates array in findings: {findings}\n\ntwins: {twins}")
    });
    let findings_lifecycle = dups
        .iter()
        .find(|d| d["symbol"] == "lifecycleState")
        .expect("lifecycleState duplicate in findings");
    assert_eq!(
        findings_lifecycle["canonical"].as_str(),
        Some(twin_canonical.as_str()),
        "findings.duplicates[].canonical must agree with twins/audit canonical pick: {findings_lifecycle}"
    );

    let audit = stdout_json(
        &run_ok(project.path(), cache.path(), &["audit", "--json"]),
        "audit --json",
    );
    let shadows = audit["shadow_exports"]["items"]
        .as_array()
        .expect("shadow_exports.items");
    assert!(
        !shadows.iter().any(|item| item["name"] == "lifecycleState"),
        "re-exported + consumed lifecycleState must not report dead_locations = 1: {shadows:?}"
    );
    assert!(
        !shadows.iter().any(|item| item["name"] == "PRIORITIES"),
        "workspace-barrel-consumed PRIORITIES must not report dead_locations = 1: {shadows:?}"
    );
    let zombie = shadows
        .iter()
        .find(|item| item["name"] == "ZOMBIE_FLAG")
        .expect("genuinely unused duplicate ZOMBIE_FLAG must still be flagged as a shadow export");
    assert_eq!(zombie["total_locations"], 2);
    assert_eq!(zombie["dead_locations"], 1);
}
