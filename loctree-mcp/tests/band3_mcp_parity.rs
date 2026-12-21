//! Band 3: CLI <-> MCP literal parity at the shared-engine seam.
//!
//! `loctree-mcp` is a bin crate, so the server itself cannot be imported here;
//! its `find` tool (modes `literal` and `occurrences`) is exercised end to end
//! by `band3_find_occurrences_alias_reads_tracked_config_and_marks_more` inside
//! `src/main.rs`, and `+N more` budget markers by `src/budget.rs`.
//!
//! What this file pins is the contract both surfaces are built on: the literal
//! universe is "snapshot files + tracked config/infra text", scanned by one
//! engine. The MCP and CLI glue call exactly these two library entry points, so
//! a query like `LU_LOCAL_API_BASE` cannot return 8 hits on one surface and 0 on
//! the other without this test (or the glue) changing.
//!
//! 𝚅𝚒𝚋𝚎𝚌𝚛𝚊𝚏𝚝𝚎𝚍. with AI Agents by Vetcoders (c)2024-2026 LibraxisAI

use std::collections::{BTreeSet, HashSet};
use std::fs;

use loctree::analyzer::occurrences::{FileScope, ScanOptions, scan_files_for_literal_query};
use loctree::text_universe::read_text_universe;

#[test]
fn literal_universe_includes_tracked_config_beside_indexed_sources() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("deploy")).unwrap();
    fs::create_dir_all(root.join("config")).unwrap();
    fs::write(
        root.join("src/app.ts"),
        "export const base = process.env.LU_LOCAL_API_BASE;\n",
    )
    .unwrap();
    fs::write(
        root.join(".env.example"),
        "LU_LOCAL_API_BASE=http://localhost\n",
    )
    .unwrap();
    fs::write(
        root.join("deploy/app.yaml"),
        "env:\n  - name: LU_LOCAL_API_BASE\n    value: http://svc\n",
    )
    .unwrap();
    fs::write(
        root.join("config/api.toml"),
        "base = \"LU_LOCAL_API_BASE\"\n",
    )
    .unwrap();

    // The snapshot carries only the analyzed source; everything else is text universe.
    let indexed: HashSet<String> = ["src/app.ts".to_string()].into_iter().collect();
    let mut contents = vec![(
        "src/app.ts".to_string(),
        fs::read_to_string(root.join("src/app.ts")).unwrap(),
    )];
    contents.extend(read_text_universe(root, &indexed));
    let borrowed: Vec<(&str, &str)> = contents
        .iter()
        .map(|(path, body)| (path.as_str(), body.as_str()))
        .collect();

    let hits = scan_files_for_literal_query(
        &borrowed,
        "LU_LOCAL_API_BASE",
        ScanOptions::default(),
        FileScope::default(),
    );
    let files: BTreeSet<&str> = hits.occurrences.iter().map(|o| o.file.as_str()).collect();
    assert_eq!(hits.total, 4, "one hit per surface file: {files:?}");
    assert_eq!(
        files,
        BTreeSet::from([
            ".env.example",
            "config/api.toml",
            "deploy/app.yaml",
            "src/app.ts"
        ])
    );

    // Without the text universe the same query is blind to three of four files:
    // the CLI/MCP 8-vs-0 divergence this band closes.
    let source_only = scan_files_for_literal_query(
        &borrowed[..1],
        "LU_LOCAL_API_BASE",
        ScanOptions::default(),
        FileScope::default(),
    );
    assert_eq!(source_only.total, 1);
}

#[test]
fn paging_leaves_a_countable_remainder_for_the_plus_n_more_marker() {
    let body = "proxy_pass a;\nproxy_pass b;\nproxy_pass c;\n";
    let files = [("nginx/site.conf", body)];
    let mut hits = scan_files_for_literal_query(
        &files,
        "proxy_pass",
        ScanOptions::default(),
        FileScope::default(),
    );
    assert_eq!(hits.total, 3);
    hits.apply_report(loctree::analyzer::occurrences::ReportOptions {
        group_by_file: false,
        count_only: false,
        offset: 0,
        limit: Some(1),
    });
    // The MCP `more` marker is `total - (offset + emitted)`.
    let remaining = hits.total.saturating_sub(hits.offset + hits.emitted);
    assert_eq!(format!("+{remaining} more"), "+2 more");
}
