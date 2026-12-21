//! Band 3 regression suite: text universe, parser accuracy, CLI flag contract.
//!
//! Everything here goes through the crate's PUBLIC surface. The TypeScript
//! multiline `async` method canary lives next to the parser
//! (`analyzer/ast_js/mod.rs`) because `analyze_js_file_ast` is `pub(crate)`.
//!
//! 𝚅𝚒𝚋𝚎𝚌𝚛𝚊𝚏𝚝𝚎𝚍. with AI Agents by Vetcoders (c)2024-2026 LibraxisAI

use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;

use loctree::analyzer::occurrences::{FileScope, ScanOptions, scan_files_for_literal_query};
use loctree::analyzer::swift::analyze_swift_file;
use loctree::cli::command::{Command, LayoutmapOptions};
use loctree::cli::{parse_command, uses_new_syntax};
use loctree::layoutmap::{LayoutFinding, TAILWIND_SCOPE_NOTE, detect_tailwind, scan_css_layout};
use loctree::slicer::{HolographicSlice, SliceConfig};
use loctree::snapshot::Snapshot;
use loctree::text_universe::{
    is_text_universe_path, read_text_universe, resolve_text_file, text_language, tracked_text_paths,
};

fn args(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| item.to_string()).collect()
}

/// Write a tracked-config fixture tree (no git: exercises the bounded walk).
fn config_fixture() -> tempfile::TempDir {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    fs::create_dir_all(root.join("nginx")).unwrap();
    fs::create_dir_all(root.join("deploy")).unwrap();
    fs::create_dir_all(root.join("App.xcodeproj")).unwrap();
    fs::write(
        root.join("nginx/site.conf"),
        "server {\n    listen 80;\n    proxy_pass http://127.0.0.1:8088;\n}\n",
    )
    .unwrap();
    fs::write(
        root.join("deploy/Caddyfile.prod"),
        "example.com {\n    reverse_proxy 127.0.0.1:8088\n}\n",
    )
    .unwrap();
    fs::write(
        root.join("Info.plist"),
        "<plist><dict><key>CSDeveloperSurface</key><true/></dict></plist>\n",
    )
    .unwrap();
    fs::write(
        root.join("App.entitlements"),
        "<plist><dict><key>CSDeveloperSurface</key><true/></dict></plist>\n",
    )
    .unwrap();
    fs::write(
        root.join("Localizable.xcstrings"),
        "{\n  \"strings\": { \"CSDeveloperSurface\": {} }\n}\n",
    )
    .unwrap();
    fs::write(
        root.join(".env.example"),
        "LU_LOCAL_API_BASE=http://localhost\n",
    )
    .unwrap();
    // A real .env is NEVER part of the universe.
    fs::write(root.join(".env"), "LU_LOCAL_API_BASE=secret-value\n").unwrap();
    fs::write(root.join("notes.txt"), "proxy_pass in a txt file\n").unwrap();
    temp
}

#[test]
fn text_universe_classifies_config_and_infra_paths() {
    for path in [
        "nginx/site.conf",
        "a/b/Caddyfile",
        "Caddyfile.prod",
        "edge.caddy",
        "Info.plist",
        "App.entitlements",
        "Localizable.xcstrings",
        "ci/pipeline.yaml",
        "ci/pipeline.yml",
        "Cargo.toml",
        ".env.example",
        "svc/.env.example",
    ] {
        assert!(
            is_text_universe_path(path),
            "{path} belongs to the universe"
        );
    }
    for path in [
        ".env",
        "src/main.rs",
        "notes.txt",
        ".conf",
        "README.md",
        "dir/",
    ] {
        assert!(
            !is_text_universe_path(path),
            "{path} must stay outside the universe"
        );
    }
    assert_eq!(text_language("Caddyfile"), "caddy");
    assert_eq!(text_language("x/Info.plist"), "plist");
    assert_eq!(text_language(".env.example"), "env");
}

#[test]
fn text_universe_reads_config_files_and_never_real_env() {
    let temp = config_fixture();
    let paths = tracked_text_paths(temp.path());
    for expected in [
        "nginx/site.conf",
        "deploy/Caddyfile.prod",
        "Info.plist",
        "App.entitlements",
        "Localizable.xcstrings",
        ".env.example",
    ] {
        assert!(
            paths.iter().any(|path| path == expected),
            "{expected} missing from {paths:?}"
        );
    }
    assert!(!paths.iter().any(|path| path == ".env"), "{paths:?}");
    assert!(!paths.iter().any(|path| path == "notes.txt"), "{paths:?}");

    let all = read_text_universe(temp.path(), &HashSet::new());
    assert_eq!(all.len(), paths.len());

    let mut already = HashSet::new();
    already.insert("nginx/site.conf".to_string());
    let rest = read_text_universe(temp.path(), &already);
    assert!(
        !rest.iter().any(|(path, _)| path == "nginx/site.conf"),
        "files the snapshot already carries are not read twice"
    );
}

#[test]
fn literal_scan_over_text_universe_hits_with_exact_lines() {
    let temp = config_fixture();
    let contents = read_text_universe(temp.path(), &HashSet::new());
    let borrowed: Vec<(&str, &str)> = contents
        .iter()
        .map(|(path, body)| (path.as_str(), body.as_str()))
        .collect();

    let proxy = scan_files_for_literal_query(
        &borrowed,
        "proxy_pass",
        ScanOptions::default(),
        FileScope::default(),
    );
    assert_eq!(proxy.total, 1, "{proxy:?}");
    assert_eq!(proxy.occurrences[0].file, "nginx/site.conf");
    assert_eq!(proxy.occurrences[0].line, 3);

    let surface = scan_files_for_literal_query(
        &borrowed,
        "CSDeveloperSurface",
        ScanOptions::default(),
        FileScope::default(),
    );
    let files: HashSet<&str> = surface
        .occurrences
        .iter()
        .map(|occ| occ.file.as_str())
        .collect();
    for expected in ["Info.plist", "App.entitlements", "Localizable.xcstrings"] {
        assert!(files.contains(expected), "{expected} not hit: {files:?}");
    }

    let env = scan_files_for_literal_query(
        &borrowed,
        "LU_LOCAL_API_BASE",
        ScanOptions::default(),
        FileScope::default(),
    );
    assert_eq!(env.total, 1, "only .env.example, never the real .env");
    assert_eq!(env.occurrences[0].file, ".env.example");
}

#[test]
fn slice_of_tracked_config_file_is_text_only_not_indexed_false() {
    let temp = config_fixture();
    let snapshot = Snapshot::new(vec![temp.path().display().to_string()]);

    let slice = HolographicSlice::from_path(&snapshot, "nginx/site.conf", &SliceConfig::default())
        .expect("a tracked config file visible in `loct tree` must be sliceable");
    assert_eq!(slice.target, "nginx/site.conf");
    assert_eq!(slice.core.len(), 1);
    assert_eq!(slice.core[0].language, "conf");
    assert_eq!(slice.core[0].loc, 4);
    assert!(slice.deps.is_empty() && slice.consumers.is_empty());
    assert!(
        slice
            .authority_labels
            .iter()
            .any(|label| label.starts_with("text-universe")),
        "the slice must say it carries no structural graph: {:?}",
        slice.authority_labels
    );

    assert!(
        HolographicSlice::from_path(&snapshot, "nginx/missing.conf", &SliceConfig::default())
            .is_none(),
        "a path that does not exist is still a miss"
    );
    assert!(
        HolographicSlice::from_path(&snapshot, "notes.txt", &SliceConfig::default()).is_none(),
        "files outside the universe stay outside"
    );
    let escaped = resolve_text_file(&[temp.path().display().to_string()], "../outside.conf");
    assert!(escaped.is_none(), "path traversal is refused");
}

#[test]
fn swift_os_entrypoints_are_not_dead() {
    let ext = "import Foundation\n\nfinal class RequestHandler: NSObject, NSExtensionRequestHandling {\n    func beginRequest(with context: NSExtensionContext) {}\n}\n";
    let analysis = analyze_swift_file(ext, "ClipDo/RequestHandler.swift".to_string());
    assert!(
        analysis.local_uses.iter().any(|u| u == "RequestHandler"),
        "NSExtensionRequestHandling conformer is instantiated by the OS: {:?}",
        analysis.local_uses
    );
    assert!(
        analysis.entry_points.is_empty(),
        "no whole-file fence: genuinely dead helpers in the same file must stay detectable"
    );
    assert!(
        analysis.local_uses.iter().any(|u| u == "beginRequest"),
        "beginRequest is credited as framework-dispatched"
    );

    let xpc = "import Foundation\n\nfinal class Gate: NSObject, NSXPCListenerDelegate {\n    func listener(_ listener: NSXPCListener, shouldAcceptNewConnection c: NSXPCConnection) -> Bool { true }\n}\n";
    let analysis = analyze_swift_file(xpc, "Gate.swift".to_string());
    assert!(analysis.local_uses.iter().any(|u| u == "Gate"));
    assert!(analysis.local_uses.iter().any(|u| u == "listener"));

    let plain = "final class Helper {\n    var listener: Int = 0\n    func ping() {}\n}\n";
    let analysis = analyze_swift_file(plain, "Helper.swift".to_string());
    assert!(
        !analysis.local_uses.iter().any(|u| u == "Helper"),
        "a plain class is not OS-instantiated"
    );
}

#[test]
fn single_line_css_rules_keep_their_selector() {
    let temp = tempfile::tempdir().expect("tempdir");
    fs::write(
        temp.path().join("app.css"),
        ".boot-head { position: sticky; z-index: 5; }\n.boot-auth { display: flex; }\n.boot-auth-row { display: grid; }\n.multi {\n  z-index: 9;\n}\n",
    )
    .unwrap();

    let findings = scan_css_layout(temp.path(), &LayoutmapOptions::default()).unwrap();
    let selector_of = |pick: fn(&LayoutFinding) -> Option<&str>| -> Vec<String> {
        findings
            .iter()
            .filter_map(pick)
            .map(str::to_string)
            .collect()
    };
    let sticky = selector_of(|f| match f {
        LayoutFinding::Sticky { selector, .. } => Some(selector.as_str()),
        _ => None,
    });
    let flex = selector_of(|f| match f {
        LayoutFinding::Flex { selector, .. } => Some(selector.as_str()),
        _ => None,
    });
    let grid = selector_of(|f| match f {
        LayoutFinding::Grid { selector, .. } => Some(selector.as_str()),
        _ => None,
    });
    assert_eq!(sticky, vec![".boot-head"]);
    assert_eq!(flex, vec![".boot-auth"]);
    assert_eq!(grid, vec![".boot-auth-row"]);
    assert!(
        findings.iter().all(|f| match f {
            LayoutFinding::ZIndex { selector, .. }
            | LayoutFinding::Sticky { selector, .. }
            | LayoutFinding::Grid { selector, .. }
            | LayoutFinding::Flex { selector, .. } => !selector.is_empty(),
        }),
        "no finding may carry an empty selector: {findings:?}"
    );
}

#[test]
fn tailwind_projects_are_disclosed_not_reported_as_zero() {
    let plain = tempfile::tempdir().expect("tempdir");
    fs::write(plain.path().join("app.css"), ".a { display: flex; }\n").unwrap();
    assert!(!detect_tailwind(plain.path()));

    let by_config = tempfile::tempdir().expect("tempdir");
    fs::write(
        by_config.path().join("tailwind.config.ts"),
        "export default {}\n",
    )
    .unwrap();
    assert!(detect_tailwind(by_config.path()));

    let by_v4_import = tempfile::tempdir().expect("tempdir");
    fs::write(
        by_v4_import.path().join("app.css"),
        "@import \"tailwindcss\";\n",
    )
    .unwrap();
    assert!(detect_tailwind(by_v4_import.path()));

    let by_package = tempfile::tempdir().expect("tempdir");
    fs::write(
        by_package.path().join("package.json"),
        "{\"devDependencies\":{\"tailwindcss\":\"^4\"}}\n",
    )
    .unwrap();
    assert!(detect_tailwind(by_package.path()));

    assert!(TAILWIND_SCOPE_NOTE.contains("Tailwind utility classes not analyzed"));
}

#[test]
fn root_flag_is_accepted_before_and_after_every_subcommand_family() {
    // Positional-root commands receive the directory as their root.
    for sub in ["cycles", "scan"] {
        for argv in [
            args(&[sub, "--root", "some/dir"]),
            args(&["--root", "some/dir", sub]),
            args(&[sub, "--root=some/dir"]),
        ] {
            assert!(uses_new_syntax(&argv), "{argv:?}");
            let parsed = parse_command(&argv)
                .unwrap_or_else(|e| panic!("{argv:?}: {e}"))
                .expect("new syntax");
            let roots = match parsed.command {
                Command::Cycles(opts) => opts.roots,
                Command::Scan(opts) => opts.roots,
                other => panic!("unexpected command for {argv:?}: {}", other.name()),
            };
            assert_eq!(roots, vec![PathBuf::from("some/dir")], "{argv:?}");
        }
    }

    // prism keeps --project as the compatible spelling and gains --root.
    let parsed = parse_command(&args(&["prism", "--root", "proj", "task one", "task two"]))
        .expect("prism --root parses")
        .expect("new syntax");
    match parsed.command {
        Command::Prism(opts) => assert_eq!(opts.project, Some(PathBuf::from("proj"))),
        other => panic!("expected prism, got {}", other.name()),
    }
    let legacy_spelling = parse_command(&args(&[
        "prism",
        "--project",
        "proj",
        "task one",
        "task two",
    ]))
    .expect("prism --project still parses")
    .expect("new syntax");
    match legacy_spelling.command {
        Command::Prism(opts) => assert_eq!(opts.project, Some(PathBuf::from("proj"))),
        other => panic!("expected prism, got {}", other.name()),
    }

    // A bare `--root DIR` with no subcommand keeps its legacy meaning.
    assert!(!uses_new_syntax(&args(&["--root", "some/dir"])));
}

#[test]
fn bad_flags_fail_loudly_with_the_flag_named() {
    for (argv, needle) in [
        (
            args(&["cycles", "--definitely-not-a-flag"]),
            "--definitely-not-a-flag",
        ),
        (args(&["scan", "--bogus"]), "--bogus"),
        (args(&["cycles", "--root"]), "--root requires a directory"),
        (
            args(&["dist", "--root", "x"]),
            "--root is not supported by 'dist'",
        ),
    ] {
        let err = match parse_command(&argv) {
            Err(message) => message,
            Ok(_) => panic!("{argv:?} must be refused, not silently accepted"),
        };
        assert!(!err.trim().is_empty(), "empty error for {argv:?}");
        assert!(err.contains(needle), "{argv:?}: `{err}` lacks `{needle}`");
    }
}

#[test]
fn json_flag_is_global_for_analysis_subcommands() {
    for sub in [
        "cycles",
        "scan",
        "routes",
        "events",
        "commands",
        "pipelines",
    ] {
        let parsed = parse_command(&args(&[sub, "--json"]))
            .unwrap_or_else(|e| panic!("{sub} --json: {e}"))
            .expect("new syntax");
        assert!(parsed.global.json, "{sub} must accept --json");
    }
}

#[test]
fn limit_and_all_are_accepted_wherever_the_handler_pages_output() {
    // (subcommand, leading positionals) for every parser whose options carry a
    // real `limit` that the handler honors.
    let cases: [(&str, &[&str]); 9] = [
        ("cycles", &[]),
        ("commands", &[]),
        ("events", &[]),
        ("twins", &[]),
        ("tagmap", &["keyword"]),
        ("audit", &[]),
        ("hotspots", &[]),
        ("follow", &["dead"]),
        ("occurrences", &["needle"]),
    ];
    for (sub, positionals) in cases {
        let mut limited = vec![sub];
        limited.extend_from_slice(positionals);
        limited.extend(["--limit", "3"]);
        parse_command(&args(&limited))
            .unwrap_or_else(|e| panic!("{sub} --limit 3 must parse: {e}"))
            .expect("new syntax");

        let mut all = limited.clone();
        all.push("--all");
        parse_command(&args(&all))
            .unwrap_or_else(|e| panic!("{sub} --limit 3 --all must parse: {e}"))
            .expect("new syntax");
    }

    // `--all` lifts a preceding `--limit` (last flag wins).
    let capped = parse_command(&args(&["cycles", "--limit", "3"]))
        .unwrap()
        .unwrap();
    match capped.command {
        Command::Cycles(opts) => assert_eq!(opts.limit, Some(3)),
        other => panic!("expected cycles, got {}", other.name()),
    }
    let lifted = parse_command(&args(&["cycles", "--limit", "3", "--all"]))
        .unwrap()
        .unwrap();
    match lifted.command {
        Command::Cycles(opts) => assert_eq!(opts.limit, None),
        other => panic!("expected cycles, got {}", other.name()),
    }
}

#[test]
fn commands_without_paged_output_refuse_limit_loudly() {
    // routes / pipelines carry no `limit` in their options and no handler
    // paging. The contract is a loud, named refusal - never a silent accept.
    for sub in ["routes", "pipelines"] {
        let err = match parse_command(&args(&[sub, "--limit", "3"])) {
            Err(message) => message,
            Ok(_) => panic!("{sub} --limit must be refused until its handler pages output"),
        };
        assert!(err.contains("--limit"), "{sub}: {err}");
    }
}

#[test]
fn find_literal_file_scope_resolves_tracked_text_universe_config_files() {
    let temp = tempfile::tempdir().expect("tempdir");
    let cache = tempfile::tempdir().expect("cache");
    let root = temp.path();

    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init", "-q"]);
    git(&["config", "user.email", "tests@vetcoders.io"]);
    git(&["config", "user.name", "Loctree Tests"]);

    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("ops/caddy")).unwrap();
    fs::write(root.join("src/index.ts"), "export const ready = true;\n").unwrap();
    fs::write(
        root.join("ops/caddy/x9bus-fleet.caddy"),
        "(x9bus_fleet) {\n\t@fleet_status path /status.json\n\thandle @fleet_status {\n\t\treverse_proxy 127.0.0.1:8765\n\t}\n}\n",
    )
    .unwrap();
    git(&["add", "src/index.ts", "ops/caddy/x9bus-fleet.caddy"]);
    git(&["commit", "-q", "-m", "init"]);

    let run_find = |argv: &[&str]| {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_loct"))
            .current_dir(root)
            .env("LOCT_CACHE_DIR", cache.path())
            .env("LOCT_OPEN_BROWSER", "0")
            .env("NO_COLOR", "1")
            .args(argv)
            .output()
            .expect("run loct");
        assert!(
            out.status.success(),
            "loct {:?} failed: {}",
            argv,
            String::from_utf8_lossy(&out.stderr)
        );
        out
    };

    let compact = run_find(&[
        "find",
        "--literal",
        "status.json",
        "--file",
        "ops/caddy/x9bus-fleet.caddy",
        "--compact",
    ]);
    let compact_stdout = String::from_utf8_lossy(&compact.stdout);
    assert!(
        compact_stdout.contains("status=resolved, resolved=true, indexed=true"),
        "expected resolved/indexed file scope for caddy config, got:\n{compact_stdout}"
    );
    assert!(
        compact_stdout.contains("ops/caddy/x9bus-fleet.caddy:2"),
        "expected exact line match inside caddy config, got:\n{compact_stdout}"
    );

    let json_out = run_find(&[
        "find",
        "--literal",
        "status.json",
        "--file",
        "ops/caddy/x9bus-fleet.caddy",
        "--json",
    ]);
    let json: serde_json::Value = serde_json::from_slice(&json_out.stdout).expect("json");
    assert_eq!(json["literal_matches"]["total"], 1, "{json}");
    assert_eq!(json["literal_matches"]["file_scope"]["resolved"], true);
    assert_eq!(json["literal_matches"]["file_scope"]["indexed"], true);
    assert_eq!(
        json["literal_matches"]["universe"]["indexed_files"], 1,
        "resolved text-universe --file scope should count the matched file: {json}"
    );
    assert_eq!(json["literal_matches"]["universe"]["scanned_files"], 1);
    assert_eq!(json["literal_trust"]["absence_trustworthy"], true);
}
