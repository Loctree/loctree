//! Query-related command handlers
//!
//! Handles: query, jq_query

use super::super::super::command::{
    BodyOptions, FindOptions, JqQueryOptions, QueryKind, QueryOptions,
};
use super::super::{
    DispatchResult, GlobalOptions, load_or_create_query_snapshot_for_roots, load_or_create_snapshot,
};

/// Standalone `find --file` searches indexed paths, including files without
/// exported symbols. With a positional query, --file remains a content scope.
pub fn handle_find_files_command(opts: &FindOptions, global: &GlobalOptions) -> DispatchResult {
    let pattern = opts.file.as_deref().unwrap_or_default();
    let regex = match regex::Regex::new(pattern) {
        Ok(regex) => regex,
        Err(error) => {
            eprintln!("[loct][error] invalid file pattern: {error}");
            return DispatchResult::Exit(2);
        }
    };
    let snapshot = match load_or_create_query_snapshot_for_roots(&opts.scan_roots(), global) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            eprintln!("[loct][error] {error}");
            return DispatchResult::Exit(1);
        }
    };
    let mut files: Vec<_> = snapshot
        .files
        .iter()
        .filter(|file| regex.is_match(&file.path))
        .filter(|file| {
            !opts.no_generated
                || !matches!(
                    crate::analyzer::classify::artifact_class(&file.path, None),
                    crate::analyzer::classify::ArtifactClass::Generated
                        | crate::analyzer::classify::ArtifactClass::Vendored
                )
        })
        .filter(|file| opts.lang.as_ref().is_none_or(|lang| lang == &file.language))
        .map(|file| file.path.as_str())
        .collect();
    files.sort_unstable();
    files.dedup();
    let total = files.len();
    let limit = if opts.all {
        total
    } else {
        opts.limit.unwrap_or(total)
    };
    let files: Vec<_> = files.into_iter().skip(opts.offset).take(limit).collect();
    let emitted = files.len();
    let has_more = opts.offset.saturating_add(emitted) < total;
    let universe = crate::analyzer::occurrences::IndexedUniverse::from_snapshot(
        &snapshot,
        crate::analyzer::occurrences::FileScope::default(),
        snapshot.files.len(),
    );
    if global.json {
        println!(
            "{}",
            serde_json::json!({
                "mode": "files", "pattern": pattern, "files": files, "total": total,
                "emitted": emitted, "offset": opts.offset, "limit": limit,
                "has_more": has_more, "truncated": emitted < total, "universe": universe,
            })
        );
    } else {
        println!("Files matching /{pattern}/ ({total} indexed paths):");
        for file in files {
            println!("  {file}");
        }
        println!(
            "accounting: total={total}, emitted={emitted}, offset={}, has_more={has_more}",
            opts.offset
        );
        println!("{}", universe.summary_line());
    }
    DispatchResult::Exit(0)
}

pub fn handle_find_where_symbol_command(
    opts: &FindOptions,
    global: &GlobalOptions,
) -> DispatchResult {
    use crate::query::query_where_symbol;

    // Every positional term is a target. Answering only the first one while
    // the accounting reads `total=1, has_more=false` is a false absence for
    // the rest (`loct find A B --where-symbol` used to drop `B` silently).
    let targets: Vec<String> = if opts.queries.is_empty() {
        opts.query.clone().into_iter().collect()
    } else {
        opts.queries.clone()
    };
    let targets: Vec<String> = targets.into_iter().filter(|t| !t.is_empty()).collect();

    if targets.is_empty() {
        eprintln!("Error: Query cannot be empty");
        return DispatchResult::Exit(1);
    }

    let roots = opts.scan_roots();
    let snapshot = match load_or_create_query_snapshot_for_roots(&roots, global) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[loct][error] {}", e);
            return DispatchResult::Exit(1);
        }
    };

    let limit = if opts.all { None } else { opts.limit };
    let results: Vec<_> = targets
        .iter()
        .map(|target| query_where_symbol(&snapshot, target).bounded(limit))
        .collect();

    // Output results
    if global.json {
        // One target keeps the historical single-object shape; several
        // targets return one object per target, in argument order.
        let serialized = if results.len() == 1 {
            serde_json::to_string_pretty(&results[0])
        } else {
            serde_json::to_string_pretty(&results)
        };
        match serialized {
            Ok(json) => println!("{}", json),
            Err(e) => {
                eprintln!("[loct][error] Failed to serialize results: {}", e);
                return DispatchResult::Exit(1);
            }
        }
    } else {
        for (index, result) in results.iter().enumerate() {
            if index > 0 {
                println!();
            }
            println!("where-symbol '{}':", result.target);
            if result.results.is_empty() {
                println!("  (no results)");
            } else {
                for m in &result.results {
                    if let Some(line) = m.line {
                        print!("  {}:{}", m.file, line);
                    } else {
                        print!("  {}", m.file);
                    }
                    if let Some(ref ctx) = m.context {
                        print!(" - {}", ctx);
                    }
                    println!();
                }
            }
            print_query_truncation(result);
        }
    }

    DispatchResult::Exit(0)
}

/// Recognize only a final `:START-END` suffix, leaving `Type::method` alone.
fn parse_body_range_target(target: &str) -> Result<Option<(&str, usize, usize)>, String> {
    let Some((file, suffix)) = target.rsplit_once(':') else {
        return Ok(None);
    };
    if file.ends_with(':') || !suffix.contains('-') {
        return Ok(None);
    }
    let invalid = || {
        format!("invalid body range '{target}': expected FILE:START-END with positive line numbers")
    };
    let (start, end) = suffix.split_once('-').ok_or_else(invalid)?;
    if file.is_empty()
        || start.is_empty()
        || end.is_empty()
        || !start.bytes().all(|b| b.is_ascii_digit())
        || !end.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(invalid());
    }
    let start: usize = start.parse().map_err(|_| invalid())?;
    let end: usize = end.parse().map_err(|_| invalid())?;
    if start == 0 || end == 0 {
        return Err(invalid());
    }
    if end < start {
        return Err(format!(
            "reversed body range '{target}': end line {end} precedes start line {start}"
        ));
    }
    Ok(Some((file, start, end)))
}

/// Coordinates are CLI-only; the indexed universe is checked before any read.
fn handle_body_range(
    snapshot: &crate::snapshot::Snapshot,
    opts: &BodyOptions,
    global: &GlobalOptions,
    file: &str,
    start: usize,
    end: usize,
) -> DispatchResult {
    if opts.file.is_some() {
        eprintln!("[loct][error] --file qualifies symbols; a body range already names its file");
        return DispatchResult::Exit(1);
    }
    let wanted = file.trim_start_matches("./");
    // Analyzer-indexed file, or a tracked config/infra text file (`*.conf`,
    // `Caddyfile*`, `*.plist`, ...) from the text universe. Anything else is
    // genuinely outside the boundary.
    let (indexed_path, indexed_language, content) =
        if let Some(indexed) = snapshot.files.iter().find(|entry| entry.path == wanted) {
            let Some(content) = crate::body::read_source(snapshot, &indexed.path) else {
                eprintln!(
                    "[loct][error] cannot read indexed source '{}' from snapshot roots",
                    indexed.path
                );
                return DispatchResult::Exit(1);
            };
            (indexed.path.clone(), indexed.language.clone(), content)
        } else if let Some(text) =
            crate::text_universe::resolve_text_file(&snapshot.metadata.roots, wanted)
        {
            let content = snapshot.metadata.roots.iter().find_map(|root| {
                crate::fs_utils::read_source_file(std::path::Path::new(root).join(&text.path)).ok()
            });
            let Some(content) = content else {
                eprintln!(
                    "[loct][error] cannot read tracked text file '{}' from snapshot roots",
                    text.path
                );
                return DispatchResult::Exit(1);
            };
            (text.path, text.language, content)
        } else {
            eprintln!("[loct][error] '{file}' is outside the snapshot boundary (indexed=false)");
            return DispatchResult::Exit(1);
        };
    let lines: Vec<&str> = content.lines().collect();
    if start > lines.len() || end > lines.len() {
        eprintln!(
            "[loct][error] body range {start}-{end} is out of range: '{}' has {} lines",
            indexed_path,
            lines.len()
        );
        return DispatchResult::Exit(1);
    }
    let cap = opts.line_cap.unwrap_or(usize::MAX).max(1);
    let total_lines = end - start + 1;
    let returned_lines = total_lines.min(cap);
    let returned_end = start + returned_lines - 1;
    let mut body = crate::body::SymbolBody {
        symbol: opts.symbol.clone(),
        file: indexed_path.clone(),
        start_line: start,
        end_line: returned_end,
        language: indexed_language.clone(),
        source: lines[start - 1..returned_end].join("\n"),
        truncated: returned_lines < total_lines,
        total_lines,
        line_cap: opts.line_cap.map(|cap| cap.max(1)),
        extent: "range".to_string(),
        read_limit: None,
    };
    if let Err(error) = crate::body::apply_read_limits(
        std::slice::from_mut(&mut body),
        opts.max_chars,
        opts.no_limit,
    ) {
        eprintln!("[loct][warning] {error}");
        return DispatchResult::Exit(1);
    }
    report_body_character_limit(&body);
    if global.json {
        match serde_json::to_string_pretty(&body) {
            Ok(json) => println!("{json}"),
            Err(error) => {
                eprintln!("[loct][error] Failed to serialize results: {error}");
                return DispatchResult::Exit(1);
            }
        }
    } else {
        println!(
            "── range [{}] {}:{}-{} ──",
            body.language, body.file, body.start_line, body.end_line
        );
        println!("{}", body.source);
        if body.truncated && body.read_limit.is_none() {
            println!(
                "  … truncated: showing {returned_lines} of {total_lines} lines (cap {cap}). Use --max-lines to widen."
            );
        }
    }
    DispatchResult::Exit(0)
}

/// Handle the `body` command - bounded symbol or coordinate source retrieval.
pub fn handle_body_command(opts: &BodyOptions, global: &GlobalOptions) -> DispatchResult {
    use crate::body::query_symbol_body_in_file;

    let range = match parse_body_range_target(&opts.symbol) {
        Ok(range) => range,
        Err(error) => {
            eprintln!("[loct][error] {error}");
            return DispatchResult::Exit(1);
        }
    };

    let roots = opts
        .root
        .as_ref()
        .map(|r| vec![r.clone()])
        .unwrap_or_else(|| vec![std::path::PathBuf::from(".")]);
    let snapshot = match load_or_create_query_snapshot_for_roots(&roots, global) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[loct][error] {}", e);
            return DispatchResult::Exit(1);
        }
    };

    if let Some((file, start, end)) = range {
        return handle_body_range(&snapshot, opts, global, file, start, end);
    }

    // `--file` is applied to candidates before any source read or re-parse.
    let mut result = query_symbol_body_in_file(
        &roots[0],
        &snapshot,
        &opts.symbol,
        opts.line_cap,
        opts.file.as_deref(),
    )
    .filtered_to_file(opts.file.as_deref());
    // Only the "no definition in --file" hint needs to know whether the name
    // resolves elsewhere; ask the index (no source reads) and only when needed.
    let had_candidates = !result.bodies.is_empty()
        || (opts.file.is_some()
            && !crate::query::query_where_symbol_indexed(&snapshot, &opts.symbol)
                .results
                .is_empty());
    if let Err(error) =
        crate::body::apply_read_limits(&mut result.bodies, opts.max_chars, opts.no_limit)
    {
        eprintln!("[loct][warning] {error}");
        return DispatchResult::Exit(1);
    }
    for body in &result.bodies {
        report_body_character_limit(body);
    }

    if global.json {
        match serde_json::to_string_pretty(&result) {
            Ok(json) => println!("{}", json),
            Err(e) => {
                eprintln!("[loct][error] Failed to serialize results: {}", e);
                return DispatchResult::Exit(1);
            }
        }
        // A module redirect is an ANSWER, not a miss: the engine named the
        // declaration site, the module file and the symbols inside it. Exiting
        // non-zero here would tell every caller (and every verifier) that the
        // query failed while the payload is full.
        let answered = !result.bodies.is_empty() || result.module_redirect.is_some();
        return DispatchResult::Exit(if answered { 0 } else { 1 });
    }

    if result.bodies.is_empty() {
        if let Some(file) = opts.file.as_deref().filter(|_| had_candidates) {
            println!(
                "body '{}': no definition in '{}' (definitions exist elsewhere).",
                result.symbol, file
            );
            println!(
                "  hint: drop --file or run `loct body {}` to list all candidates.",
                result.symbol
            );
        } else if let Some(redirect) = &result.module_redirect {
            render_module_redirect(redirect);
            // Answered — see the JSON path above for why this is Exit(0).
            return DispatchResult::Exit(0);
        } else {
            println!("body '{}': (no source body found)", result.symbol);
            println!(
                "  hint: run `loct query where-symbol {}` to locate the symbol first.",
                result.symbol
            );
        }
        return DispatchResult::Exit(1);
    }

    if result.bodies.len() > 1 {
        println!(
            "body '{}': multiple exact definitions found; choose one:",
            result.symbol
        );
        for body in &result.bodies {
            println!(
                "  {}:{}-{} [{}]",
                body.file, body.start_line, body.end_line, body.language
            );
        }
        println!(
            "  hint: qualify with --file <path>, or use a qualified symbol, e.g. path::sym or Type::method."
        );
        return DispatchResult::Exit(1);
    }

    for body in &result.bodies {
        println!(
            "── {} [{}] {}:{}-{} ──",
            body.symbol, body.language, body.file, body.start_line, body.end_line
        );
        println!("{}", body.source);
        if body.extent == crate::body::EXTENT_WINDOW {
            println!(
                "  … extent unproven: showing a fixed {}-line window; the body's real end \
                 was not confirmed (truncated: true).",
                body.end_line - body.start_line + 1
            );
        } else if body.truncated && body.read_limit.is_none() {
            println!(
                "  … truncated: showing {} of {} lines (cap {}). Use --max-lines to widen.",
                body.end_line - body.start_line + 1,
                body.total_lines,
                body.line_cap.unwrap_or(body.total_lines)
            );
        }
        println!();
    }

    DispatchResult::Exit(0)
}

fn report_body_character_limit(body: &crate::body::SymbolBody) {
    if let Some(limit) = &body.read_limit {
        eprintln!(
            "[loct][warning] Explicit --max-chars limited {} to {} of {} characters. Use --no-limit for full output.",
            body.file, limit.returned_chars, limit.total_chars
        );
    }
}

/// Render the `body` answer for a name that turned out to be a module.
///
/// The old text was a dead end — "(no source body found)" plus a hint at
/// `where-symbol`, which itself answered nothing. This prints what the engine
/// actually knows: the declaration site, the file the module resolves to, the
/// symbols inside it that DO have bodies, and the fuzzy near-misses that
/// `find --json` was already carrying in `fuzzy_suggestions`.
fn render_module_redirect(redirect: &crate::body::ModuleRedirect) {
    use crate::body::MODULE_REDIRECT_SYMBOL_CAP;

    println!(
        "body '{}': that name is a MODULE, not a symbol with a source body.",
        redirect.module
    );
    for decl in &redirect.declarations {
        match (decl.line, decl.module_file.as_deref()) {
            (Some(line), Some(path)) => {
                println!("  declared: {}:{}  ->  {}", decl.declared_in, line, path)
            }
            (Some(line), None) => println!("  declared: {}:{}", decl.declared_in, line),
            (None, Some(path)) => println!("  declared: {}  ->  {}", decl.declared_in, path),
            (None, None) => println!("  declared: {}", decl.declared_in),
        }
    }

    if !redirect.symbols.is_empty() {
        println!("  symbols in it (these have bodies):");
        for sym in redirect.symbols.iter().take(MODULE_REDIRECT_SYMBOL_CAP) {
            match sym.line {
                Some(line) => println!("    {} [{}]  {}:{}", sym.name, sym.kind, sym.file, line),
                None => println!("    {} [{}]  {}", sym.name, sym.kind, sym.file),
            }
        }
        if redirect.symbols.len() > MODULE_REDIRECT_SYMBOL_CAP {
            println!(
                "    … {} more (loct focus on the module directory for the full list)",
                redirect.symbols.len() - MODULE_REDIRECT_SYMBOL_CAP
            );
        }
    }

    if !redirect.suggestions.is_empty() {
        let hints: Vec<String> = redirect
            .suggestions
            .iter()
            .map(|s| format!("{} ({:.2})", s.symbol, s.score))
            .collect();
        println!("  did you mean: {}", hints.join(", "));
    }

    // Best next command, in order of how much it resembles what was asked:
    // the top name-similarity hit, then the first symbol with a real body
    // (constants are `decl` — offering `loct body CERTAIN_WEIGHT` for a query
    // about `health_score` is technically valid and practically useless).
    let next = redirect
        .suggestions
        .first()
        .map(|s| s.symbol.clone())
        .or_else(|| {
            redirect
                .symbols
                .iter()
                .find(|s| s.kind != "decl")
                .or_else(|| redirect.symbols.first())
                .map(|s| s.name.clone())
        });
    if let Some(next) = next {
        println!("  hint: loct body {}", next);
    }
}

/// Handle the query command directly
pub fn handle_query_command(opts: &QueryOptions, global: &GlobalOptions) -> DispatchResult {
    use crate::query::{
        SwiftTypeResolutionStatus, classify_swift_type_references, query_component_of,
        query_where_symbol, query_who_imports,
    };

    // Load snapshot (auto-scan if missing). Honor --root/--project from find/query.
    let roots = opts.scan_roots();
    let snapshot = match load_or_create_query_snapshot_for_roots(&roots, global) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[loct][error] {}", e);
            return DispatchResult::Exit(1);
        }
    };

    if matches!(opts.kind, QueryKind::SwiftTypes) {
        let source = match crate::fs_utils::read_source_file(&opts.target) {
            Ok(source) => source,
            Err(e) => {
                eprintln!("[loct][error] Failed to read {}: {}", opts.target, e);
                return DispatchResult::Exit(1);
            }
        };
        let result = classify_swift_type_references(&snapshot, &opts.target, &source);

        if global.json {
            match serde_json::to_string_pretty(&result) {
                Ok(json) => println!("{}", json),
                Err(e) => {
                    eprintln!("[loct][error] Failed to serialize results: {}", e);
                    return DispatchResult::Exit(1);
                }
            }
        } else {
            println!("swift-types '{}':", result.target);
            if result.references.is_empty() {
                println!("  (no type-position references)");
            } else {
                for reference in &result.references {
                    match reference.status {
                        SwiftTypeResolutionStatus::Resolved => {
                            if let Some(definition) = &reference.definition {
                                let line = definition
                                    .line
                                    .map(|line| format!(":{}", line))
                                    .unwrap_or_default();
                                print!(
                                    "  {}: RESOLVED -> {}{}",
                                    reference.name, definition.file, line
                                );
                                if let Some(ctx) = &definition.context {
                                    print!(" - {}", ctx);
                                }
                                println!(" (ref line {})", reference.line);
                            } else {
                                println!(
                                    "  {}: RESOLVED (ref line {})",
                                    reference.name, reference.line
                                );
                            }
                        }
                        SwiftTypeResolutionStatus::External => {
                            println!(
                                "  {}: EXTERNAL (Swift/Foundation/SwiftUI allowlist, ref line {})",
                                reference.name, reference.line
                            );
                        }
                        SwiftTypeResolutionStatus::Unresolved => {
                            let symbol_id = reference.symbol_id.as_deref().unwrap_or("");
                            println!(
                                "  {}: UNRESOLVED {} (ref line {})",
                                reference.name, symbol_id, reference.line
                            );
                        }
                    }
                }
            }
        }

        return DispatchResult::Exit(0);
    }

    // Execute the query
    let result = match opts.kind {
        QueryKind::WhoImports => query_who_imports(&snapshot, &opts.target),
        QueryKind::WhereSymbol => query_where_symbol(&snapshot, &opts.target),
        QueryKind::ComponentOf => query_component_of(&snapshot, &opts.target),
        QueryKind::SwiftTypes => unreachable!("swift-types handled before QueryResult path"),
    };
    let result = if matches!(opts.kind, QueryKind::WhereSymbol) {
        result.bounded(if opts.all { None } else { opts.limit })
    } else {
        result
    };

    // Output results
    if global.json {
        // JSON output
        match serde_json::to_string_pretty(&result) {
            Ok(json) => println!("{}", json),
            Err(e) => {
                eprintln!("[loct][error] Failed to serialize results: {}", e);
                return DispatchResult::Exit(1);
            }
        }
    } else {
        // Human-readable output
        println!("{} '{}':", result.kind, result.target);
        if result.results.is_empty() {
            println!("  (no results)");
        } else {
            for m in &result.results {
                if let Some(line) = m.line {
                    print!("  {}:{}", m.file, line);
                } else {
                    print!("  {}", m.file);
                }
                if let Some(ref ctx) = m.context {
                    print!(" - {}", ctx);
                }
                println!();
            }
        }
        print_query_truncation(&result);
    }

    if let Some(error) = &result.error {
        eprintln!("[loct][error] {error}");
        if !result.candidates.is_empty() {
            eprintln!("[loct][error] nearest files:");
            for candidate in &result.candidates {
                eprintln!("  {candidate}");
            }
        }
        return DispatchResult::Exit(1);
    }

    DispatchResult::Exit(0)
}

/// Execute an S-expression query.
///
/// `loct query ast` is a parser seam: `QueryKind` does not yet carry an `Ast`
/// variant (`options.rs` is handled separately).  callers use
/// [`crate::ast_query::execute_ast_query`] directly. This handler is the CLI
/// shape those bands dispatch once the subcommand is registered.
#[allow(dead_code)]
pub fn handle_ast_query(
    root: &std::path::Path,
    query: &str,
    lang: Option<&str>,
    files: &[String],
    limit: Option<usize>,
    global: &GlobalOptions,
) -> DispatchResult {
    use crate::ast_query::{AstQueryRequest, execute_ast_query};

    let roots = vec![root.to_path_buf()];
    let snapshot = match load_or_create_query_snapshot_for_roots(&roots, global) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            eprintln!("[loct][error] {error}");
            return DispatchResult::Exit(1);
        }
    };
    let request = AstQueryRequest {
        root,
        query,
        lang,
        files,
        // Handler default. `execute_ast_query` treats `None` as unlimited.
        limit: Some(limit.unwrap_or(100)),
        live: None,
    };
    match execute_ast_query(&snapshot, &request) {
        Ok(report) => {
            if global.json {
                match serde_json::to_string_pretty(&report) {
                    Ok(json) => println!("{json}"),
                    Err(error) => {
                        eprintln!("[loct][error] Failed to serialize results: {error}");
                        return DispatchResult::Exit(1);
                    }
                }
            } else if report.matches.is_empty() {
                let languages = if report.languages_scanned.is_empty() {
                    "(no language)".to_string()
                } else {
                    report.languages_scanned.join(", ")
                };
                println!("ast query: (no matches)");
                println!("  scanned {} file(s) in {languages}", report.files_scanned);
            } else {
                for hit in &report.matches {
                    let symbol = hit.enclosing_symbol.as_deref().unwrap_or("-");
                    println!(
                        "{}:{}:{} [{}] {} {} {}",
                        hit.file,
                        hit.line,
                        hit.column,
                        hit.language,
                        hit.capture_name,
                        symbol,
                        hit.snippet
                    );
                }
                if report.truncated {
                    println!(
                        "  … showing {} of {} matches",
                        report.matches.len(),
                        report.total
                    );
                }
            }
            DispatchResult::Exit(0)
        }
        Err(error) => {
            eprintln!("[loct][error] {error}");
            DispatchResult::Exit(1)
        }
    }
}

fn print_query_truncation(result: &crate::query::QueryResult) {
    println!(
        "  accounting: total={}, emitted={}, offset={}, truncated={}, has_more={}",
        result.total, result.emitted, result.offset, result.truncated, result.has_more
    );
    println!("  {}", result.universe.summary_line());
    if result.truncated {
        println!(
            "  … showing {} of {} exact definitions; qualify the symbol, pass --limit <N>, or use --all.",
            result.results.len(),
            result.total
        );
    }
}

/// Artifacts the jq surface can be pointed at with `--artifact <name>`.
///
/// `snapshot` is the historical default and stays first. The rest are the
/// sibling artifacts a full `loct` run already writes next to it — the place
/// where `.summary`, `.dead_parrots` and `.cycles` actually live.
pub const QUERYABLE_ARTIFACTS: &[&str] = &[
    "snapshot", "agent", "findings", "analysis", "manifest", "handlers", "dead", "circular",
];

/// Directory holding snapshot.json and its sibling artifacts for `root`.
fn artifacts_dir_for(root: &std::path::Path) -> std::path::PathBuf {
    let snapshot_path = super::inventory::resolve_snapshot_path(root);
    snapshot_path
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| root.to_path_buf())
}

/// Which sibling artifacts carry `key` at their top level.
///
/// Runs only on the miss path: a wrong key should not cost a scan, but once
/// the answer is "not here" the honest follow-up is "then where" — read from
/// disk, not from a hardcoded table that can rot away from the producers.
fn artifacts_carrying_key(dir: &std::path::Path, key: &str, skip: &str) -> Vec<String> {
    QUERYABLE_ARTIFACTS
        .iter()
        .filter(|name| **name != skip)
        .filter(|name| {
            let path = dir.join(format!("{name}.json"));
            crate::fs_utils::read_source_file(&path)
                .ok()
                .and_then(|body| serde_json::from_str::<serde_json::Value>(&body).ok())
                .and_then(|value| value.as_object().map(|obj| obj.contains_key(key)))
                .unwrap_or(false)
        })
        .map(|name| (*name).to_string())
        .collect()
}

/// Report a top-level key miss instead of answering `null` in silence.
///
/// A missing top-level key is a miss, not a value: the caller asked the
/// document a question it cannot answer, and jq's `null` hides that behind a
/// legal-looking result. Deeper misses stay silent on purpose — see
/// [`crate::jaq_query::leading_top_level_key`].
fn report_top_level_miss(
    key: &str,
    doc: &serde_json::Value,
    source_label: &str,
    artifacts_dir: Option<&std::path::Path>,
    current_artifact: &str,
) {
    let available: Vec<&str> = doc
        .as_object()
        .map(|obj| obj.keys().map(String::as_str).collect())
        .unwrap_or_default();
    eprintln!("[loct][error] no key '.{key}' in {source_label}");
    eprintln!(
        "[loct][hint] available top-level keys: {}",
        available.join(", ")
    );
    let Some(dir) = artifacts_dir else {
        return;
    };
    let elsewhere = artifacts_carrying_key(dir, key, current_artifact);
    if let Some(first) = elsewhere.first() {
        eprintln!(
            "[loct][hint] '.{key}' lives in: {} — try: loct '.{key}' --artifact {first}",
            elsewhere.join(", ")
        );
    } else if !dir.join("findings.json").is_file() {
        eprintln!(
            "[loct][hint] findings artifacts are not materialized yet — run `loct` (full pass), then `loct '.dead_parrots | length' --artifact findings`"
        );
    }
}

/// Handle the jq query command - execute jaq filter on snapshot or a sibling artifact
pub fn handle_jq_query_command(opts: &JqQueryOptions, global: &GlobalOptions) -> DispatchResult {
    use crate::jaq_query::{JaqExecutor, format_output, leading_top_level_key};
    use std::path::Path;

    let artifact_name = opts.artifact.as_deref().unwrap_or("snapshot");

    // Resolve the scan directory once. snapshot.json and every sibling artifact
    // live side by side in it, so one resolution serves both branches below and
    // the "then where does this key live" probe on the miss path.
    let explicit_snapshot = if let Some(ref explicit_path) = opts.snapshot_path {
        use crate::snapshot::Snapshot;
        match Snapshot::find_latest_snapshot(Some(explicit_path.as_ref())) {
            Ok(p) => Some(p),
            Err(e) => {
                eprintln!("[loct][error] {}", e);
                eprintln!("[loct][hint] Specified snapshot path not found.");
                return DispatchResult::Exit(1);
            }
        }
    } else {
        None
    };

    let checkout = crate::snapshot::Snapshot::find_loctree_root(Path::new("."))
        .unwrap_or_else(|| Path::new(".").to_path_buf());
    let artifacts_dir = match explicit_snapshot {
        Some(ref path) => path.parent().map(|p| p.to_path_buf()),
        None => {
            if let Err(e) = crate::snapshot::validate_cache_base_for_root(&checkout) {
                eprintln!("[loct][error] {e}");
                return DispatchResult::Exit(1);
            }
            Some(artifacts_dir_for(&checkout))
        }
    };

    // Load the document the filter runs against.
    let (source_json, source_label) = if artifact_name != "snapshot" {
        let Some(ref dir) = artifacts_dir else {
            eprintln!("[loct][error] cannot resolve the artifact directory");
            return DispatchResult::Exit(1);
        };
        let path = dir.join(format!("{artifact_name}.json"));
        let body = match if explicit_snapshot.is_some() {
            crate::fs_utils::read_source_file(&path)
        } else {
            crate::snapshot::validate_cache_path_for_root(&checkout, &path)
                .and_then(|()| crate::fs_utils::read_to_string_within(dir, &path))
        } {
            Ok(body) => body,
            Err(e) => {
                eprintln!(
                    "[loct][error] artifact '{artifact_name}' not readable at {}: {e}",
                    path.display()
                );
                eprintln!(
                    "[loct][hint] run `loct` (full pass) to materialize findings artifacts, then retry"
                );
                return DispatchResult::Exit(1);
            }
        };
        match serde_json::from_str::<serde_json::Value>(&body) {
            Ok(v) => (v, format!("{artifact_name}.json")),
            Err(e) => {
                eprintln!(
                    "[loct][error] artifact '{artifact_name}' at {} is not valid JSON: {e}",
                    path.display()
                );
                return DispatchResult::Exit(1);
            }
        }
    } else {
        let mut snapshot = if let Some(ref snapshot_path) = explicit_snapshot {
            match std::fs::read_to_string(snapshot_path)
                .map_err(std::io::Error::other)
                .and_then(|content| {
                    serde_json::from_str::<crate::snapshot::Snapshot>(&content)
                        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
                }) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("[loct][error] Failed to load snapshot: {}", e);
                    return DispatchResult::Exit(1);
                }
            }
        } else {
            // No explicit path - use load_or_create_snapshot for auto-scan
            match load_or_create_snapshot(Path::new("."), global) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("[loct][error] {}", e);
                    return DispatchResult::Exit(1);
                }
            }
        };

        // Query the graph, without serializing internal scanner receipts.
        for file in &mut snapshot.files {
            file.scan_reuse = None;
        }
        match serde_json::to_value(&snapshot) {
            Ok(v) => (v, "snapshot.json".to_string()),
            Err(e) => {
                eprintln!("[loct][error] Failed to serialize snapshot: {}", e);
                return DispatchResult::Exit(1);
            }
        }
    };

    // A missing top-level key is a miss, not a value. jq would answer `null`
    // and the caller would read that as "the repo has no summary" instead of
    // "this document has no such key"; name what IS there instead.
    if let Some(key) = leading_top_level_key(&opts.filter)
        && source_json
            .as_object()
            .is_some_and(|obj| !obj.contains_key(&key))
    {
        report_top_level_miss(
            &key,
            &source_json,
            &source_label,
            artifacts_dir.as_deref(),
            artifact_name,
        );
        return DispatchResult::Exit(1);
    }

    let snapshot_json = source_json;

    // Execute the jaq filter
    let executor = JaqExecutor::new();
    let results = match executor.execute(
        &opts.filter,
        &snapshot_json,
        &opts.string_args,
        &opts.json_args,
    ) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("[loct][error] Filter execution failed: {}", e);
            return DispatchResult::Exit(1);
        }
    };

    // Output results
    for result in &results {
        let output = format_output(result, opts.raw_output, opts.compact_output);
        println!("{}", output);
    }

    // Exit status mode: exit 1 if no results or all results are false/null
    if opts.exit_status {
        if results.is_empty() {
            return DispatchResult::Exit(1);
        }

        // Check if all results are false or null
        let all_false_or_null = results
            .iter()
            .all(|v| v.is_null() || (v.as_bool().is_some() && !v.as_bool().unwrap()));

        if all_false_or_null {
            return DispatchResult::Exit(1);
        }
    }

    DispatchResult::Exit(0)
}

/// Options for symbol-level `loct impact <file> --symbol <S>`.
///
/// Lives here until the command parser carries the flags: the parser and
/// `ImpactCommandOptions` are defined by the command parser. The dispatcher builds
/// this from `--symbol`, `--depth`, `--reverse`, `--include-tests`, `--limit`
/// and `--all`, then calls [`handle_deep_impact_command`].
#[derive(Debug, Clone, Default)]
pub struct DeepImpactCommandOptions {
    /// File that defines the symbol (path or unique suffix).
    pub target: String,
    /// Symbol to walk back from: `name` or `Type::name`.
    pub symbol: String,
    /// Maximum hops; `None` uses `DEEP_IMPACT_DEFAULT_DEPTH`.
    pub depth: Option<usize>,
    /// Present production and test reachers under separate keys.
    pub reverse: bool,
    /// Print test-file reachers instead of only counting them.
    pub include_tests: bool,
    /// Paths per partition; `None` uses `DEEP_IMPACT_DEFAULT_LIMIT`.
    pub limit: Option<usize>,
    /// Print every path, ignoring `limit`.
    pub all: bool,
    pub root: Option<std::path::PathBuf>,
}

/// `loct impact <file> --symbol <S>`: witness paths from every symbol that
/// reaches `S`, merging snapshot bridges with extra cross-boundary
/// edges (UniFFI, XPC, HTTP, DTO).
pub fn handle_deep_impact_with_edges(
    opts: &DeepImpactCommandOptions,
    extra_edges: &[crate::impact::CrossBoundaryEdge],
    global: &GlobalOptions,
) -> DispatchResult {
    use crate::impact::{
        DEEP_IMPACT_DEFAULT_DEPTH, DEEP_IMPACT_DEFAULT_LIMIT, DeepImpactOptions, ImpactTargetError,
        deep_impact, format_deep_impact_text, resolve_live_impact_target,
    };

    if opts.symbol.trim().is_empty() {
        eprintln!("[loct][error] --symbol needs a symbol name (`name` or `Type::name`)");
        return DispatchResult::Exit(1);
    }
    let target_path = std::path::Path::new(&opts.target);
    let cwd = std::env::current_dir().unwrap_or_default();
    let root = if target_path.is_absolute() && !target_path.starts_with(&cwd) {
        std::iter::successors(target_path.parent(), |p| p.parent())
            .find(|p| p.join(".git").exists())
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| opts.root.clone().unwrap_or(cwd.clone()))
    } else {
        opts.root.clone().unwrap_or(cwd.clone())
    };
    let snapshot = match load_or_create_snapshot(&root, global) {
        Ok(snapshot) => snapshot,
        Err(e) => {
            eprintln!("[loct][error] {}", e);
            return DispatchResult::Exit(1);
        }
    };
    let rel_target = target_path
        .strip_prefix(&root)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or(opts.target.clone());
    let resolved = match resolve_live_impact_target(&snapshot, &root, &rel_target) {
        Ok(resolved) => resolved,
        Err(err) => {
            eprintln!("[loct][error] {err}");
            if !err.candidates().is_empty() {
                eprintln!("[loct][hint] Candidates: {}", err.candidates().join(", "));
            }
            if matches!(err, ImpactTargetError::NotInSnapshot { .. }) {
                eprintln!(
                    "[loct][hint] `--symbol` needs the file that DEFINES the symbol; run `loct find {}` to locate it",
                    opts.symbol
                );
            }
            return DispatchResult::Exit(1);
        }
    };

    let options = DeepImpactOptions {
        max_depth: opts.depth.unwrap_or(DEEP_IMPACT_DEFAULT_DEPTH),
        reverse: opts.reverse,
        include_tests: opts.include_tests,
        limit: if opts.all {
            None
        } else {
            Some(opts.limit.unwrap_or(DEEP_IMPACT_DEFAULT_LIMIT))
        },
    };
    let result = match deep_impact(
        &snapshot,
        &resolved,
        opts.symbol.trim(),
        &options,
        extra_edges,
    ) {
        Ok(result) => result,
        Err(err) => {
            eprintln!("[loct][error] {err}");
            return DispatchResult::Exit(1);
        }
    };
    if global.json {
        match serde_json::to_string_pretty(&result) {
            Ok(json) => println!("{}", json),
            Err(e) => {
                eprintln!("[loct][error] Failed to serialize: {}", e);
                return DispatchResult::Exit(1);
            }
        }
    } else {
        print!("{}", format_deep_impact_text(&result));
    }
    DispatchResult::Exit(0)
}

#[cfg(test)]
mod project_root_tests {
    use super::*;
    use crate::cli::command::{FindOptions, QueryKind, QueryOptions};
    use crate::query::query_where_symbol;
    use crate::snapshot::test_env;
    use std::fs;
    use std::path::PathBuf;
    use std::process::Command as Proc;

    fn git_init_with_file(root: &std::path::Path, rel: &str, body: &str) {
        fs::create_dir_all(root.join(PathBuf::from(rel).parent().unwrap_or(root))).unwrap();
        fs::write(root.join(rel), body).unwrap();
        let run = |args: &[&str]| {
            let out = Proc::new("git")
                .args(args)
                .current_dir(root)
                .output()
                .expect("git");
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(&["init"]);
        run(&["config", "user.email", "t@t.com"]);
        run(&["config", "user.name", "t"]);
        run(&["add", "."]);
        run(&["commit", "-m", "seed"]);
    }

    /// End-to-end: --project scopes where-symbol / who-imports load path so a
    /// unique symbol in sibling-a is found under that project and not under
    /// sibling-b (skeptic cluster B gap).
    // `isolated_cache()` swaps two process-global env vars (LOCT_CACHE_DIR,
    // LOCT_ALLOW_NON_GIT_ROOT), so every holder must be serialized — a
    // concurrent test swapping LOCT_CACHE_DIR between this test's scan and its
    // load makes the snapshot land in one cache and be looked up in another.
    // Every other isolated_cache() caller in the crate is already #[serial];
    // this one was not, which is why it failed only on the Linux runner.
    #[test]
    #[serial_test::serial]
    fn where_symbol_and_who_imports_honor_explicit_project_root() {
        let (_cache_dir, _cache_env) = test_env::isolated_cache();
        let base = tempfile::tempdir().unwrap();
        let sibling_a = base.path().join("sibling-a");
        let sibling_b = base.path().join("sibling-b");
        fs::create_dir_all(sibling_a.join("src")).unwrap();
        fs::create_dir_all(sibling_b.join("src")).unwrap();

        git_init_with_file(&sibling_a, "src/lib.rs", "pub fn UNIQUE_SYM_AAA() {}\n");
        git_init_with_file(&sibling_b, "src/lib.rs", "pub fn OTHER_ONLY_SYM() {}\n");

        let global = GlobalOptions {
            quiet: true,
            force_non_git: false,
            ..Default::default()
        };

        // where-symbol --project sibling-a finds the unique symbol
        let snap_a =
            load_or_create_query_snapshot_for_roots(std::slice::from_ref(&sibling_a), &global)
                .expect("scan sibling-a");
        let hit_a = query_where_symbol(&snap_a, "UNIQUE_SYM_AAA");
        assert!(
            !hit_a.results.is_empty(),
            "where-symbol under sibling-a must find UNIQUE_SYM_AAA; got {hit_a:?}"
        );

        // Same symbol under sibling-b: not present
        let snap_b =
            load_or_create_query_snapshot_for_roots(std::slice::from_ref(&sibling_b), &global)
                .expect("scan sibling-b");
        let hit_b = query_where_symbol(&snap_b, "UNIQUE_SYM_AAA");
        assert!(
            hit_b.results.is_empty(),
            "where-symbol under sibling-b must not invent UNIQUE_SYM_AAA; got {hit_b:?}"
        );

        // Wiring: FindOptions / QueryOptions scan_roots carry project
        let find_opts = FindOptions {
            queries: vec!["UNIQUE_SYM_AAA".into()],
            where_symbol: true,
            roots: vec![sibling_a.clone()],
            ..Default::default()
        };
        assert_eq!(find_opts.scan_roots(), vec![sibling_a.clone()]);

        let query_opts = QueryOptions {
            kind: QueryKind::WhoImports,
            target: "src/lib.rs".into(),
            limit: None,
            all: false,
            roots: vec![sibling_a.clone()],
        };
        assert_eq!(query_opts.scan_roots(), vec![sibling_a]);

        // Handler entry (where-symbol) returns 0 when scoped correctly
        let result = handle_find_where_symbol_command(&find_opts, &global);
        assert!(matches!(result, DispatchResult::Exit(0)));
    }

    #[test]
    #[serial_test::serial]
    fn body_root_flag_scopes_lookup() {
        let (_cache_dir, _cache_env) = test_env::isolated_cache();
        let base = tempfile::tempdir().unwrap();
        let sibling_a = base.path().join("sibling-a");
        let sibling_b = base.path().join("sibling-b");
        fs::create_dir_all(sibling_a.join("src")).unwrap();
        fs::create_dir_all(sibling_b.join("src")).unwrap();

        git_init_with_file(
            &sibling_a,
            "src/lib.rs",
            "pub fn UNIQUE_BODY_SYM_AAA() {\n    let val = 100;\n}\n",
        );
        git_init_with_file(
            &sibling_b,
            "src/lib.rs",
            "pub fn OTHER_BODY_SYM_BBB() {\n    let val = 200;\n}\n",
        );

        let global = GlobalOptions {
            quiet: true,
            json: true,
            force_non_git: false,
            ..Default::default()
        };

        // loct body UNIQUE_BODY_SYM_AAA --root sibling-a succeeds
        let body_opts_a = BodyOptions {
            symbol: "UNIQUE_BODY_SYM_AAA".into(),
            line_cap: None,
            max_chars: None,
            no_limit: false,
            file: None,
            root: Some(sibling_a.clone()),
        };
        let res_a = handle_body_command(&body_opts_a, &global);
        assert!(
            matches!(res_a, DispatchResult::Exit(0)),
            "body command with root sibling-a must succeed"
        );

        // loct body UNIQUE_BODY_SYM_AAA --root sibling-b fails (not in sibling-b)
        let body_opts_b = BodyOptions {
            symbol: "UNIQUE_BODY_SYM_AAA".into(),
            line_cap: None,
            max_chars: None,
            no_limit: false,
            file: None,
            root: Some(sibling_b.clone()),
        };
        let res_b = handle_body_command(&body_opts_b, &global);
        assert!(
            matches!(res_b, DispatchResult::Exit(1)),
            "body command with root sibling-b must fail for UNIQUE_BODY_SYM_AAA"
        );

        // Also verify snapshot source reading: reading through query_symbol_body works with root
        let snap_a =
            load_or_create_query_snapshot_for_roots(std::slice::from_ref(&sibling_a), &global)
                .expect("scan sibling-a");
        let body_result = crate::body::query_symbol_body(&snap_a, "UNIQUE_BODY_SYM_AAA", None);
        assert_eq!(body_result.bodies.len(), 1);
        assert!(body_result.bodies[0].source.contains("let val = 100;"));
        assert_eq!(body_result.bodies[0].extent, crate::body::EXTENT_BRACE);
        assert!(!body_result.bodies[0].truncated);
    }
}
