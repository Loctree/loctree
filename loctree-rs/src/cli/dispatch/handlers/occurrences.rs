//! `loct occurrences <query>` handler — literal exact query scan.
//!
//! Loads (or creates) the snapshot, enumerates its files, reads each file's
//! raw bytes, and reports every literal occurrence of the queried text.
//! Identifier-like queries stay token-boundary aware; phrase/punctuation queries
//! behave as fixed strings. Primary matches are never AST/fuzzy hits. Zero-hit
//! output may add separate symbol-table near-match hints, never evidence.
//!
//! `--regex` switches the same command to pattern evaluation over raw file
//! text, sharing the engine, coverage line and paging with `find --regex`.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use super::super::super::command::{FindOptions, OccurrencesOptions};
use super::super::{DispatchResult, GlobalOptions, load_or_create_query_snapshot_for_roots};
use crate::analyzer::occurrences::{
    FileScope, FileScopeResolution, GroupedEntity, LiteralOccurrence, MatchMode, OccurrenceResults,
    ReportOptions, ScanOptions, ScopeClassification, attach_near_matches, enrich_with_snapshot,
    expand_literal_patterns, group_by_entity, positional_dot_query_error, scan_files_multi_literal,
    scan_files_with, scan_files_with_regex_opts,
};
use crate::analyzer::search::{FuzzySuggestion, literal_fuzzy_suggestions};
use crate::output_budget::{INLINE_LIST_MAX, NEXT_COMMANDS_MAX, inline_top, more_tail};
use crate::snapshot::Snapshot;

mod find_context;

/// Retain literal hits by repeatable file and language filters.
///
/// Empty `files` and `langs` with `no_file_context == false` is a pure no-op:
/// the parser seam (`--file`, `--lang`, `--no-file-context`) is not registered
/// yet, and recounting an unfiltered result would rewrite `suggested_next`.
/// When a filter is active, counters and file context are rebuilt from the
/// kept hits. `--no-file-context` clears `file_context` after that rebuild.
pub fn apply_occurrence_filters(
    results: &mut OccurrenceResults,
    files: &[String],
    langs: &[String],
    no_file_context: bool,
) {
    if files.is_empty() && langs.is_empty() && !no_file_context {
        return;
    }
    if !files.is_empty() || !langs.is_empty() {
        results.occurrences.retain(|hit| {
            occurrence_file_matches(&hit.file, files) && occurrence_lang_matches(&hit.file, langs)
        });
        results.sync_hit_rollups();
    }
    if no_file_context {
        results.file_context.clear();
    }
}

fn normalize_occ_path(path: &str) -> String {
    let slash = path.replace('\\', "/");
    let mut trimmed = slash.as_str();
    while let Some(rest) = trimmed.strip_prefix("./") {
        trimmed = rest;
    }
    trimmed.to_string()
}

fn occurrence_file_matches(path: &str, filters: &[String]) -> bool {
    if filters.is_empty() {
        return true;
    }
    let path = normalize_occ_path(path);
    filters.iter().any(|filter| {
        let filter = normalize_occ_path(filter);
        path == filter || path.ends_with(&format!("/{filter}"))
    })
}

fn occurrence_lang_matches(path: &str, langs: &[String]) -> bool {
    if langs.is_empty() {
        return true;
    }
    let path = normalize_occ_path(path);
    let Some(ext) = path
        .rsplit('/')
        .next()
        .unwrap_or(path.as_str())
        .rsplit_once('.')
    else {
        return false;
    };
    let ext = ext.1.to_ascii_lowercase();
    langs.iter().any(|lang| {
        occurrence_lang_extensions(lang.trim())
            .iter()
            .any(|candidate| *candidate == ext)
    })
}

fn occurrence_lang_extensions(lang: &str) -> &'static [&'static str] {
    match lang.to_ascii_lowercase().as_str() {
        "rust" | "rs" => &["rs"],
        "typescript" | "ts" | "tsx" => &["ts", "tsx"],
        "javascript" | "js" | "jsx" | "mjs" | "cjs" => &["js", "jsx", "mjs", "cjs"],
        "python" | "py" => &["py"],
        "swift" => &["swift"],
        "css" | "scss" | "sass" | "less" => &["css", "scss", "sass", "less"],
        "c" | "h" => &["c", "h"],
        "cpp" | "cc" | "cxx" | "hpp" | "hh" => &["cpp", "cc", "cxx", "hpp", "hh"],
        "objc" | "m" | "mm" => &["m", "mm"],
        _ => &[],
    }
}

/// Handle the `occurrences` command directly (does not go through ParsedArgs).
pub fn handle_occurrences_command(
    opts: &OccurrencesOptions,
    global: &GlobalOptions,
) -> DispatchResult {
    let roots: Vec<PathBuf> = if opts.roots.is_empty() {
        vec![PathBuf::from(".")]
    } else {
        opts.roots.clone()
    };

    if opts.regex {
        return handle_occurrences_regex(opts, &roots, global);
    }

    let patterns = expand_literal_patterns(std::slice::from_ref(&opts.ident));
    if patterns.is_empty() {
        eprintln!(
            "[loct][error] 'occurrences' requires an identifier. Usage: loct occurrences <ident>"
        );
        return DispatchResult::Exit(1);
    }

    let query_global = query_global_options(global);
    let snapshot = match load_or_create_query_snapshot_for_roots(&roots, &query_global) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[loct][error] {}", e);
            return DispatchResult::Exit(1);
        }
    };

    let base = roots.first().cloned().unwrap_or_else(|| PathBuf::from("."));
    let (contents, overlay) = read_literal_contents(&snapshot, &base, opts.include_untracked);
    let borrowed = contents
        .iter()
        .map(|(p, c)| (p.as_str(), c.as_str()))
        .collect::<Vec<_>>();
    let mut results = scan_multi_literal(
        &borrowed,
        &patterns,
        ScanOptions {
            whole_token: opts.whole_token,
            no_generated: opts.no_generated,
        },
        FileScope::default(),
    );
    enrich_with_snapshot(&mut results, &snapshot);
    if opts.exclude_tests {
        results.exclude_test_hits(&snapshot);
    }
    if results.total == 0 && !opts.exclude_tests {
        for pattern in &patterns {
            let mut probe = scan_files_with(
                std::iter::empty::<(&str, &str)>(),
                pattern,
                ScanOptions {
                    whole_token: opts.whole_token,
                    no_generated: opts.no_generated,
                },
            );
            attach_near_matches(&mut probe, &snapshot.files);
            results.near_matches.extend(probe.near_matches);
        }
        results
            .near_matches
            .sort_by(|a, b| a.symbol.cmp(&b.symbol).then(a.file.cmp(&b.file)));
        results
            .near_matches
            .dedup_by(|a, b| a.symbol == b.symbol && a.file == b.file);
    }
    results.declare_snapshot_universe(&snapshot, FileScope::default());
    // Repeatable --file / --lang / --no-file-context are a parser seam.
    // Empty slices keep this a no-op until options.rs grows the flags.
    apply_occurrence_filters(&mut results, &[], &[], false);
    shape_report(
        &mut results,
        ReportOptions {
            group_by_file: opts.group_by_file,
            count_only: opts.count_only,
            offset: opts.offset,
            limit: opts.limit,
        },
        opts.paths_only,
    );
    apply_untracked_overlay(&mut results, overlay);

    let zero_hit_ctx = ZeroHitCtx {
        project_root: Some(base.as_path()),
        snapshot_stale: snapshot.is_stale(&base),
    };
    if global.json {
        match serde_json::to_string_pretty(&results) {
            Ok(json) => println!("{}", json),
            Err(e) => {
                eprintln!("[loct][error] Failed to serialize results: {}", e);
                return DispatchResult::Exit(1);
            }
        }
    } else if opts.paths_only {
        print_paths_only(&occurrences_header(&results), &results, || {
            print_human_zero_hit(&results, zero_hit_ctx)
        });
    } else {
        print_human(&results, opts.compact, zero_hit_ctx);
    }

    DispatchResult::Exit(0)
}

/// Handle `loct occurrences <pattern> --regex` — pattern mode of the literal
/// oracle.
///
/// Flag parity with `find --regex`, not a second implementation: same
/// `scan_files_with_regex` engine, same snapshot universe, same coverage line,
/// same `--limit/--offset` paging. Before this existed, an agent that had just
/// run `loct find --regex 'PAT'` and reached for `loct occurrences 'PAT'
/// --regex` to cross-check it got "Unknown option" — which on the surface
/// whose whole job is confirming the other one is indistinguishable from the
/// tool disagreeing.
///
/// Like `find --regex`, this deliberately skips `enrich_with_snapshot`: a
/// pattern is not a symbol name, so resolving it against the symbol table would
/// invent structure the match never had.
fn handle_occurrences_regex(
    opts: &OccurrencesOptions,
    roots: &[PathBuf],
    global: &GlobalOptions,
) -> DispatchResult {
    let pattern = opts.ident.trim();
    if pattern.is_empty() {
        eprintln!(
            "[loct][error] 'occurrences --regex' requires a pattern. Usage: loct occurrences <pattern> --regex"
        );
        return DispatchResult::Exit(1);
    }
    let re = match regex::Regex::new(pattern) {
        Ok(re) => re,
        Err(e) => {
            // Loud by design, exactly as in `find --regex`: a malformed pattern
            // must never pass as a trustworthy "0 matches".
            eprintln!("[loct][error] invalid --regex pattern '{}': {}", pattern, e);
            return DispatchResult::Exit(1);
        }
    };

    let query_global = query_global_options(global);
    let snapshot = match load_or_create_query_snapshot_for_roots(roots, &query_global) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[loct][error] {}", e);
            return DispatchResult::Exit(1);
        }
    };

    let base = roots.first().cloned().unwrap_or_else(|| PathBuf::from("."));
    let (contents, overlay) = read_literal_contents(&snapshot, &base, opts.include_untracked);
    let borrowed = contents
        .iter()
        .map(|(p, c)| (p.as_str(), c.as_str()))
        .collect::<Vec<_>>();
    let mut results = scan_files_with_regex_opts(
        borrowed,
        &re,
        FileScope::default(),
        ScanOptions {
            whole_token: false,
            no_generated: opts.no_generated,
        },
    );
    if opts.no_generated {
        let snapshot_generated: std::collections::HashSet<&str> = snapshot
            .files
            .iter()
            .filter(|f| f.is_generated)
            .map(|f| f.path.as_str())
            .collect();
        if !snapshot_generated.is_empty() {
            let mut kept = Vec::new();
            let mut newly_skipped = 0;
            for occ in results.occurrences.drain(..) {
                if snapshot_generated.contains(occ.file.as_str()) {
                    newly_skipped += 1;
                } else {
                    kept.push(occ);
                }
            }
            if newly_skipped > 0 {
                if let Some(ref mut n) = results.generated_skipped {
                    *n += newly_skipped;
                }
                results.occurrences = kept;
                results.total = results.occurrences.len();
                results.emitted = results.total;
                let mut seen = std::collections::BTreeSet::new();
                for occ in &results.occurrences {
                    seen.insert(occ.file.clone());
                }
                results.files_matched = seen.len();
                results.refresh_coverage_line();
            } else {
                results.occurrences = kept;
            }
        }
    }
    results.declare_snapshot_universe(&snapshot, FileScope::default());
    if opts.exclude_tests {
        results.exclude_test_hits(&snapshot);
    }
    apply_occurrence_filters(&mut results, &[], &[], false);
    shape_report(
        &mut results,
        ReportOptions {
            group_by_file: opts.group_by_file,
            count_only: opts.count_only,
            offset: opts.offset,
            limit: opts.limit,
        },
        opts.paths_only,
    );
    apply_untracked_overlay(&mut results, overlay);

    let zero_hit_ctx = ZeroHitCtx {
        project_root: Some(base.as_path()),
        snapshot_stale: snapshot.is_stale(&base),
    };
    if global.json {
        match serde_json::to_string_pretty(&results) {
            Ok(json) => println!("{}", json),
            Err(e) => {
                eprintln!("[loct][error] Failed to serialize results: {}", e);
                return DispatchResult::Exit(1);
            }
        }
    } else if opts.paths_only {
        print_paths_only(&occurrences_header(&results), &results, || {
            print_human_zero_hit(&results, zero_hit_ctx)
        });
    } else {
        print_human(&results, opts.compact, zero_hit_ctx);
    }

    DispatchResult::Exit(0)
}

/// Handle `loct find --literal <query>` — literal truth mode of `find`.
///
/// Built directly on the W1-A occurrences substrate so its primary results are
/// byte-for-byte identical to `loct occurrences`. Fuzzy name-similarity
/// suggestions are computed separately and returned in their own labeled
/// section; they are NEVER promoted into the literal matches. This is what lets
/// an agent trust `--literal` absence: when the mode says literal, the answer
/// is literal, and suggestions stay behind the glass.
///
/// Multi-pattern OR (agent anti-grep surface):
/// - `loct find A B` → exact OR of A and B
/// - `loct find 'A|B'` → same, per-term exact literals. A metachar in a
///   term (`.` / `(`) is that term's text, not a veto of the split.
///   Real regex OR is `--regex`. This prevents the silent fixed_string-0
///   trap on pipes.
pub fn handle_find_literal_command(opts: &FindOptions, global: &GlobalOptions) -> DispatchResult {
    if let Some(err) = positional_dot_query_error(&opts.queries) {
        eprintln!("[loct][error] {err}");
        return DispatchResult::Exit(1);
    }
    let patterns = literal_find_patterns(opts);
    if patterns.is_empty() {
        eprintln!(
            "[loct][error] 'find --literal' requires a query. Usage: loct find --literal <query> [query...]"
        );
        return DispatchResult::Exit(1);
    }
    let display_query = patterns.join("|");

    let roots = opts.scan_roots();
    let query_global = query_global_options(global);
    let snapshot = match load_or_create_query_snapshot_for_roots(&roots, &query_global) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[loct][error] {}", e);
            return DispatchResult::Exit(1);
        }
    };

    let base = roots.first().cloned().unwrap_or_else(|| PathBuf::from("."));
    let (contents, overlay) = read_literal_contents(&snapshot, &base, opts.include_untracked);
    let borrowed = contents
        .iter()
        .map(|(p, c)| (p.as_str(), c.as_str()))
        .collect::<Vec<_>>();
    let file_scope = resolve_find_file_scope(opts.file.as_deref(), &snapshot, &contents);
    let scan_scope = file_scope
        .as_ref()
        .map(FileScopeResolution::scan_scope)
        .unwrap_or_default();

    // PRIMARY: literal truth layer (identical substrate to `loct occurrences`).
    // Multi-pattern expands agent `A|B` / multi-arg into exact-literal union.
    let mut literal_matches = scan_multi_literal(
        &borrowed,
        &patterns,
        ScanOptions {
            whole_token: opts.whole_token,
            no_generated: opts.no_generated,
        },
        scan_scope,
    );
    enrich_with_snapshot(&mut literal_matches, &snapshot);
    if opts.exclude_tests {
        literal_matches.exclude_test_hits(&snapshot);
    }
    if literal_matches.total == 0 && !opts.exclude_tests {
        for pattern in &patterns {
            let mut probe = scan_files_with(
                std::iter::empty::<(&str, &str)>(),
                pattern,
                ScanOptions {
                    whole_token: opts.whole_token,
                    no_generated: opts.no_generated,
                },
            );
            attach_near_matches(&mut probe, &snapshot.files);
            literal_matches.near_matches.extend(probe.near_matches);
        }
        literal_matches
            .near_matches
            .sort_by(|a, b| a.symbol.cmp(&b.symbol).then(a.file.cmp(&b.file)));
        literal_matches
            .near_matches
            .dedup_by(|a, b| a.symbol == b.symbol && a.file == b.file);
    }
    declare_find_snapshot_universe(
        &mut literal_matches,
        &snapshot,
        file_scope.as_ref(),
        scan_scope,
        &overlay.text_universe_paths,
    );
    let file_scope_resolved = file_scope.as_ref().is_none_or(|scope| scope.resolved);
    let file_scoped = file_scope.as_ref().is_some_and(|scope| scope.resolved);
    literal_matches.file_scope = file_scope;
    rewrite_unresolved_file_scope_coverage(&mut literal_matches);
    let aicx_memory = opts.with_aicx.then(|| {
        let symbols =
            crate::analyzer::search::occurrence_memory_symbols(&snapshot, &literal_matches);
        crate::analyzer::search::resolve_find_memory(
            opts.preset
                .map_or(display_query.as_str(), |preset| preset.history_query()),
            &snapshot,
            opts.aicx_project.clone(),
            &symbols,
        )
        .map_err(|error| crate::analyzer::search::aicx_memory_error(&error))
    });
    shape_report(
        &mut literal_matches,
        ReportOptions {
            group_by_file: opts.group_by_file,
            count_only: opts.count_only,
            offset: opts.offset,
            limit: opts.limit,
        },
        opts.paths_only,
    );
    apply_untracked_overlay(&mut literal_matches, overlay);

    // SECONDARY (strictly separate): fuzzy name-similarity hints, labeled
    // `source: "fuzzy"`. Never merged into `literal_matches`.
    // When a file/path scope is active, keep fuzzy suggestions inside that
    // scope so `loct find <sym> <path>` never dumps unrelated repo-wide matches.
    let mut fuzzy_files =
        crate::analyzer::occurrences::search_files(&snapshot.files, opts.exclude_tests);
    if let Some(scope) = literal_matches.file_scope.as_ref() {
        let allowed: std::collections::HashSet<&str> =
            scope.matched_paths.iter().map(String::as_str).collect();
        fuzzy_files
            .to_mut()
            .retain(|file| allowed.contains(file.path.as_str()));
    }
    let fuzzy_suggestions = if patterns.len() == 1 {
        literal_fuzzy_suggestions(patterns[0].as_str(), &fuzzy_files)
    } else {
        let mut all = Vec::new();
        for pattern in &patterns {
            all.extend(literal_fuzzy_suggestions(pattern, &fuzzy_files));
        }
        all
    };

    // Multi-literal expansion of `A|B` is exact-string OR, not regex evaluation.
    // Absence for the scanned universe is trustworthy for each simple pattern
    // (and their union). Absolute whole-repo absence is not, while exclusion
    // boundaries remain (outside_snapshot / unreadable / …).
    let multi = patterns.len() > 1 || literal_matches.match_mode == MatchMode::MultiLiteral;
    let looks_like_regex = !multi && query_has_regex_metachars(display_query.as_str());
    let zero_hit_ctx = ZeroHitCtx {
        project_root: Some(base.as_path()),
        snapshot_stale: snapshot.is_stale(&base),
    };
    let absence = absence_trust(
        &literal_matches.universe,
        file_scope_resolved,
        file_scoped,
        looks_like_regex,
        literal_matches.total,
        named_zero_hit_exclusion(&literal_matches, zero_hit_ctx),
    );

    let mut symbol_context = if !opts.literal_explicit
        && !opts.compact
        && !literal_matches.slim
        && patterns.len() == 1
        && literal_matches.query_kind == crate::analyzer::occurrences::QueryKind::Identifier
        && literal_matches.total > 0
    {
        Some(find_context::SymbolContext::collect(
            &snapshot,
            &literal_matches,
        ))
    } else {
        None
    };

    if let (Some(context), Some(Ok(memory))) = (&mut symbol_context, &aicx_memory) {
        context.attach_memory(memory);
    }

    let surface = opts
        .preset
        .map(|_| crate::analyzer::cursor_surface::cursor_surface_authority(&snapshot));
    if global.json {
        let mut payload = serde_json::json!({
            "mode": "literal",
            "query": display_query,
            "patterns": patterns,
            "interpreted_as": literal_matches.match_mode.interpreted_as(),
            "literal_matches": literal_matches,
            // Mode-stable alias. Without it the envelope key changes with the
            // mode (`literal_matches` here, `regex_matches` under --regex), so a
            // parser written against one silently yields zero occurrences on the
            // other — it reads as "not found" rather than "wrong key", which is
            // the exact failure shape the coverage line exists to prevent.
            // Duplicates the payload on purpose: the mode-specific key stays for
            // existing consumers (loctree-lsp and loctree-mcp both read it).
            "matches": literal_matches,
            "fuzzy_suggestions": fuzzy_suggestions,
            "literal_trust": {
                "query_has_regex_metachars": looks_like_regex,
                "matched_as_exact_string": true,
                "multi_literal": multi,
                // Scanned-universe trust (historical key). Absolute whole-repo
                // claims must also check absence_scope / exclusion_caveat.
                "absence_trustworthy": absence.for_scanned,
                "absence_trustworthy_for_scanned": absence.for_scanned,
                "absolute_absence_trustworthy": absence.absolute,
                "absence_scope": absence.scope,
                "exclusion_caveat": absence.exclusion_caveat,
                "file_scope_resolved": file_scope_resolved,
            },
        });
        crate::analyzer::search::attach_find_memory(&mut payload, aicx_memory.as_ref());
        if let Some(surface) = &surface {
            payload["surface_authority"] = surface.clone();
        }
        attach_paths_only_json(&mut payload, &literal_matches);
        if let Some(context) = &symbol_context {
            match serde_json::to_value(context) {
                Ok(context) => payload["symbol_context"] = context,
                Err(error) => {
                    eprintln!("[loct][error] Failed to serialize symbol context: {error}");
                    return DispatchResult::Exit(1);
                }
            }
        }
        match serde_json::to_string_pretty(&payload) {
            Ok(json) => println!("{}", json),
            Err(e) => {
                eprintln!("[loct][error] Failed to serialize results: {}", e);
                return DispatchResult::Exit(1);
            }
        }
    } else if opts.paths_only {
        print_paths_only(
            &literal_find_header(&literal_matches),
            &literal_matches,
            || {
                print_zero_hit_absence(
                    &literal_matches,
                    AbsenceMode::Literal,
                    looks_like_regex,
                    zero_hit_ctx,
                )
            },
        );
    } else if opts.compact {
        print_human(&literal_matches, true, zero_hit_ctx);
    } else {
        print_literal_find_human(
            display_query.as_str(),
            &literal_matches,
            &fuzzy_suggestions,
            zero_hit_ctx,
            !opts.literal_explicit,
            symbol_context.as_ref(),
        );
    }

    if !global.json {
        crate::analyzer::search::print_find_memory(aicx_memory.as_ref());
        if let Some(surface) = &surface {
            println!("\nSwift surface authority: {surface:#}");
        }
    }

    DispatchResult::Exit(0)
}

/// Scan one or more exact-literal patterns and merge (engine-shared path).
fn scan_multi_literal(
    files: &[(&str, &str)],
    patterns: &[String],
    opts: ScanOptions,
    scope: FileScope<'_>,
) -> OccurrenceResults {
    scan_files_multi_literal(files, patterns, opts, scope)
}

/// Handle `loct find --regex <pattern>` — regex over raw file TEXT.
///
/// This is the mode `--literal` could never be: `--literal` is exact-string and,
/// on a query carrying regex metacharacters, can only report "matched as exact
/// string" (private contributor feedback (not exported) 2026-06-21 — the dangerous false-clean). `--regex`
/// actually compiles and evaluates the pattern, so a clean result is genuinely
/// trustworthy. It keeps loct's artifact-fence coverage accounting and per-hit
/// context labels (comment / string_literal / code) that the grep/sed fallback
/// cannot give — exactly where verification trust matters most.
pub fn handle_find_regex_command(opts: &FindOptions, global: &GlobalOptions) -> DispatchResult {
    let mut pattern = literal_find_ident(opts);
    if let Some(preset) = opts.preset {
        pattern = Some(preset.expand(pattern.as_deref().unwrap_or_default(), true));
    }
    let pattern = match pattern {
        Some(p) if !p.trim().is_empty() => p,
        _ => {
            eprintln!(
                "[loct][error] 'find --regex' requires a pattern. Usage: loct find --regex <pattern>"
            );
            return DispatchResult::Exit(1);
        }
    };

    let re = match regex::Regex::new(pattern.trim()) {
        Ok(re) => re,
        Err(e) => {
            // A failed compile is loud by design: never let a malformed pattern
            // pass as a trustworthy "0 matches".
            eprintln!(
                "[loct][error] invalid --regex pattern '{}': {}",
                pattern.trim(),
                e
            );
            return DispatchResult::Exit(1);
        }
    };

    let roots = opts.scan_roots();
    let query_global = query_global_options(global);
    let snapshot = match load_or_create_query_snapshot_for_roots(&roots, &query_global) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[loct][error] {}", e);
            return DispatchResult::Exit(1);
        }
    };

    let base = roots.first().cloned().unwrap_or_else(|| PathBuf::from("."));
    let (contents, overlay) = read_literal_contents(&snapshot, &base, opts.include_untracked);
    let borrowed = contents
        .iter()
        .map(|(p, c)| (p.as_str(), c.as_str()))
        .collect::<Vec<_>>();
    let file_scope = resolve_find_file_scope(opts.file.as_deref(), &snapshot, &contents);
    let scan_scope = file_scope
        .as_ref()
        .map(FileScopeResolution::scan_scope)
        .unwrap_or_default();

    let mut matches = scan_files_with_regex_opts(
        borrowed,
        &re,
        scan_scope,
        ScanOptions {
            whole_token: false,
            no_generated: opts.no_generated,
        },
    );
    if opts.no_generated {
        let snapshot_generated: std::collections::HashSet<&str> = snapshot
            .files
            .iter()
            .filter(|f| f.is_generated)
            .map(|f| f.path.as_str())
            .collect();
        if !snapshot_generated.is_empty() {
            let mut kept = Vec::new();
            let mut newly_skipped = 0;
            for occ in matches.occurrences.drain(..) {
                if snapshot_generated.contains(occ.file.as_str()) {
                    newly_skipped += 1;
                } else {
                    kept.push(occ);
                }
            }
            if newly_skipped > 0 {
                if let Some(ref mut n) = matches.generated_skipped {
                    *n += newly_skipped;
                }
                matches.occurrences = kept;
                matches.total = matches.occurrences.len();
                matches.emitted = matches.total;
                let mut seen = std::collections::BTreeSet::new();
                for occ in &matches.occurrences {
                    seen.insert(occ.file.clone());
                }
                matches.files_matched = seen.len();
                matches.refresh_coverage_line();
            } else {
                matches.occurrences = kept;
            }
        }
    }
    // No enrich_with_snapshot: a regex pattern is not a symbol name, so symbol
    // resolution against it would be meaningless. Matches stay raw-text truth.
    declare_find_snapshot_universe(
        &mut matches,
        &snapshot,
        file_scope.as_ref(),
        scan_scope,
        &overlay.text_universe_paths,
    );
    if opts.exclude_tests {
        matches.exclude_test_hits(&snapshot);
    }
    let file_scope_resolved = file_scope.as_ref().is_none_or(|scope| scope.resolved);
    let file_scoped = file_scope.as_ref().is_some_and(|scope| scope.resolved);
    matches.file_scope = file_scope;
    rewrite_unresolved_file_scope_coverage(&mut matches);
    let aicx_memory = opts.with_aicx.then(|| {
        let symbols = crate::analyzer::search::occurrence_memory_symbols(&snapshot, &matches);
        crate::analyzer::search::resolve_find_memory(
            opts.preset
                .map_or(pattern.as_str(), |preset| preset.history_query()),
            &snapshot,
            opts.aicx_project.clone(),
            &symbols,
        )
        .map_err(|error| crate::analyzer::search::aicx_memory_error(&error))
    });
    shape_report(
        &mut matches,
        ReportOptions {
            group_by_file: opts.group_by_file,
            count_only: opts.count_only,
            offset: opts.offset,
            limit: opts.limit,
        },
        opts.paths_only,
    );
    apply_untracked_overlay(&mut matches, overlay);

    let zero_hit_ctx = ZeroHitCtx {
        project_root: Some(base.as_path()),
        snapshot_stale: snapshot.is_stale(&base),
    };
    let absence = absence_trust(
        &matches.universe,
        file_scope_resolved,
        file_scoped,
        false,
        matches.total,
        named_zero_hit_exclusion(&matches, zero_hit_ctx),
    );

    let surface = opts
        .preset
        .map(|_| crate::analyzer::cursor_surface::cursor_surface_authority(&snapshot));
    if global.json {
        let mut payload = serde_json::json!({
            "mode": "regex",
            "query": pattern,
            "interpreted_as": matches.match_mode.interpreted_as(),
            "regex_matches": matches,
            // Mode-stable alias — see the literal branch above.
            "matches": matches,
            "regex_trust": {
                "pattern_compiled": true,
                // Pattern was evaluated as a pattern over the scanned universe.
                // Absolute whole-repo absence is conditional when exclusions>0.
                "absence_trustworthy": absence.for_scanned,
                "absence_trustworthy_for_scanned": absence.for_scanned,
                "absolute_absence_trustworthy": absence.absolute,
                "absence_scope": absence.scope,
                "exclusion_caveat": absence.exclusion_caveat,
                "file_scope_resolved": file_scope_resolved,
            },
        });
        crate::analyzer::search::attach_find_memory(&mut payload, aicx_memory.as_ref());
        if let Some(surface) = &surface {
            payload["surface_authority"] = surface.clone();
        }
        attach_paths_only_json(&mut payload, &matches);
        match serde_json::to_string_pretty(&payload) {
            Ok(json) => println!("{}", json),
            Err(e) => {
                eprintln!("[loct][error] Failed to serialize results: {}", e);
                return DispatchResult::Exit(1);
            }
        }
    } else if opts.paths_only {
        print_paths_only(
            &regex_find_header(pattern.trim(), &matches),
            &matches,
            || print_zero_hit_absence(&matches, AbsenceMode::Regex, false, zero_hit_ctx),
        );
    } else {
        print_regex_find_human(pattern.trim(), &matches, zero_hit_ctx);
    }

    if !global.json {
        crate::analyzer::search::print_find_memory(aicx_memory.as_ref());
        if let Some(surface) = &surface {
            println!("\nSwift surface authority: {surface:#}");
        }
    }

    DispatchResult::Exit(0)
}

/// Machine-readable absence trust for JSON surfaces (literal + regex).
struct AbsenceTrust {
    /// Trustworthy for the scanned/indexed universe (and resolved file scope).
    for_scanned: bool,
    /// Absolute whole-repo (or whole-file when file-scoped) trust.
    absolute: bool,
    /// `"absolute" | "scanned_universe" | "untrustworthy"`.
    scope: &'static str,
    exclusion_caveat: Option<String>,
}

/// Extra signals the zero-hit printer needs beyond the result payload.
#[derive(Clone, Copy, Default)]
struct ZeroHitCtx<'a> {
    project_root: Option<&'a Path>,
    snapshot_stale: bool,
}

fn absence_trust(
    universe: &crate::analyzer::occurrences::IndexedUniverse,
    file_scope_resolved: bool,
    file_scoped: bool,
    looks_like_regex_literal: bool,
    total: usize,
    named_exclusion: Option<String>,
) -> AbsenceTrust {
    let for_scanned =
        file_scope_resolved && universe.scan_complete && (total > 0 || !looks_like_regex_literal);
    // File-scoped resolved queries prove absence inside that one path.
    // Repo-wide queries cannot claim absolute absence while exclusion
    // boundaries remain (outside_snapshot always lists unindexed gaps).
    let absolute = for_scanned
        && named_exclusion.is_none()
        && (file_scoped || !universe.has_exclusion_boundary());
    let scope = if !for_scanned {
        "untrustworthy"
    } else if absolute {
        "absolute"
    } else {
        "scanned_universe"
    };
    // Named causes (unresolved / .loctignore path / stale snapshot) beat the
    // generic outside_snapshot caveat. Only surface a caveat when absolute
    // trust is withheld — otherwise agents see a contradictory pair.
    let exclusion_caveat = if absolute {
        None
    } else if named_exclusion.is_some() {
        named_exclusion
    } else {
        universe.absence_exclusion_caveat()
    };
    AbsenceTrust {
        for_scanned,
        absolute,
        scope,
        exclusion_caveat,
    }
}

/// Unresolved `--file` must not look like an empty-repo scan (`scanned 0 of 0`).
/// The coverage line becomes a named selector failure instead of a false vacuum.
fn rewrite_unresolved_file_scope_coverage(results: &mut OccurrenceResults) {
    let Some(scope) = results.file_scope.as_ref() else {
        return;
    };
    if scope.resolved {
        return;
    }
    results.coverage_line = format!(
        "file scope status={} requested=`{}` — selector did not resolve; this is not a scanned-0-of-0 empty universe",
        scope.status, scope.requested
    );
}

fn file_scope_loctignore_hint(
    project_root: Option<&Path>,
    scope: Option<&FileScopeResolution>,
) -> Option<String> {
    let (root, scope) = (project_root?, scope?);
    if scope.resolved {
        return None;
    }
    crate::fs_utils::loctignore_exclusion_hint(root, &scope.requested)
}

/// Human zero-hit sentence that names the cause instead of a generic
/// "absence is (not) trustworthy".
fn zero_hit_absence_text(
    results: &OccurrenceResults,
    mode: AbsenceMode,
    looks_like_regex: bool,
    ctx: ZeroHitCtx<'_>,
) -> String {
    let interpreted = format!("interpreted_as: {}", results.match_mode.interpreted_as());
    if !results.universe.scan_complete {
        return format!(
            "not found — absence is NOT trustworthy because at least one indexed path could not be scanned ({interpreted})"
        );
    }

    let file_scope = results.file_scope.as_ref();
    let unresolved = file_scope.is_some_and(|scope| !scope.resolved);
    if unresolved {
        let requested = file_scope.map(|s| s.requested.as_str()).unwrap_or("");
        let status = file_scope.map(|s| s.status).unwrap_or("unresolved");
        if let Some(hint) = file_scope_loctignore_hint(ctx.project_root, file_scope) {
            return format!(
                "not found — file scope status={status}; excluded-by-.loctignore `{requested}` — {hint} ({interpreted})"
            );
        }
        if ctx.snapshot_stale {
            return format!(
                "not found — file scope status={status}; requested `{requested}` is not in this snapshot, and the snapshot is stale — absence is NOT trustworthy (rescan with `loct scan`) ({interpreted})"
            );
        }
        return format!(
            "not found — file scope status={status}; requested `{requested}` did not resolve to an indexed path — absence is NOT trustworthy ({interpreted})"
        );
    }

    if matches!(mode, AbsenceMode::Literal) && looks_like_regex {
        return format!(
            "0 exact-string matches — NOT a trustworthy absence: the query contains regex metacharacters and `--literal` matches literally, so a pattern was never evaluated. For a regex search use a pattern-aware tool. ({interpreted})"
        );
    }

    if ctx.snapshot_stale {
        return format!(
            "not found — snapshot is stale; absence is NOT trustworthy (rescan with `loct scan`) ({interpreted})"
        );
    }

    let file_scoped = file_scope.is_some_and(|scope| scope.resolved);
    if !file_scoped && let Some(caveat) = results.universe.absence_exclusion_caveat() {
        let prefix = match mode {
            AbsenceMode::Regex => "not found — pattern evaluated; ",
            AbsenceMode::Literal => "not found — literal ",
        };
        return format!("{prefix}{caveat} ({interpreted})");
    }
    match mode {
        AbsenceMode::Regex => {
            format!("not found — pattern evaluated; absence is trustworthy ({interpreted})")
        }
        AbsenceMode::Literal => {
            format!("not found — literal absence is trustworthy ({interpreted})")
        }
    }
}

/// Human render for `find --regex`. Mirrors the literal printer's structure
/// (coverage line, per-file rollup, page, per-hit role label) but labels the
/// header as regex and never prints fuzzy suggestions (there are none).
fn print_regex_find_human(pattern: &str, results: &OccurrenceResults, ctx: ZeroHitCtx<'_>) {
    println!("{}", regex_find_header(pattern, results));
    if !results.coverage_line.is_empty() {
        println!("  {}", results.coverage_line);
    }
    print_file_scope(results);
    if results.total == 0 {
        print_zero_hit_absence(results, AbsenceMode::Regex, false, ctx);
        return;
    }
    print_file_rollup(results);
    print_page(results);
    print_role_summary(results);
    if results.slim {
        println!("  (match list suppressed — count_only/slim)");
        print_suggested_next(results);
        return;
    }
    print_occurrence_rows(&results.occurrences, false);
    // Only on a non-empty hit set: the zero-hit suggestion pair is worded for
    // *literal* absence ("broaden from literal absence…"), which would be a
    // lie in regex mode where the pattern really was evaluated.
    print_suggested_next(results);
}

/// Max further columns named inline before the list is elided with `…`.
const MAX_GROUPED_COLS: usize = 5;

/// Spans of consecutive equal keys as `(start_index, len)`, covering `keys` in
/// order. Pure and total: an empty input yields an empty span list.
///
/// Callers rely on the *consecutive* wording: occurrence sets are sorted by
/// `(file, line, column)`, so same-line hits are always adjacent, and a set
/// that is not sorted simply groups less — never wrongly.
fn line_group_spans<K: PartialEq>(keys: &[K]) -> Vec<(usize, usize)> {
    let mut spans: Vec<(usize, usize)> = Vec::new();
    for (i, key) in keys.iter().enumerate() {
        if let Some(last) = spans.last_mut()
            && &keys[last.0] == key
        {
            last.1 += 1;
        } else {
            spans.push((i, 1));
        }
    }
    spans
}

/// The ` (+N more at cols …)` tail for hits collapsed into one printed row.
///
/// Empty when nothing was collapsed. At most [`MAX_GROUPED_COLS`] columns are
/// named; the rest become `…`. The count is always the FULL number of
/// collapsed hits — the row must never under-report how much it folded.
fn more_cols_suffix(extra_cols: &[usize]) -> String {
    if extra_cols.is_empty() {
        return String::new();
    }
    let shown = extra_cols
        .iter()
        .take(MAX_GROUPED_COLS)
        .map(|c| c.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let elided = if extra_cols.len() > MAX_GROUPED_COLS {
        ",…"
    } else {
        ""
    };
    format!(" (+{} more at cols {}{})", extra_cols.len(), shown, elided)
}

/// Per-hit annotations (resolved definition, enclosing symbol, fan-in, ignore
/// flag) rendered as the row's trailing detail.
fn occurrence_detail_suffix(occ: &LiteralOccurrence, include_ignored: bool) -> String {
    let mut suffix = String::new();
    if let Some(definition) = &occ.resolved_definition {
        suffix.push_str(&format!("  => {}", definition.symbol_id));
    }
    if let Some(enclosing) = &occ.enclosing_symbol {
        suffix.push_str(&format!("  in {}", enclosing.symbol_id));
    }
    if let Some(facts) = &occ.enclosing_facts {
        // A5: `fan_in` is the FILE's importer count, not the symbol's usage
        // count — a 4-importer file can still export a symbol nobody calls.
        // Label both explicitly so neither reads as the other.
        suffix.push_str(&format!(
            "  [file-fan-in {}, symbol-uses {}, {}]",
            facts.fan_in,
            facts.symbol_usages,
            if facts.exported { "exported" } else { "local" }
        ));
    }
    if include_ignored && occ.ignored {
        suffix.push_str("  [ignored: .loctignore]");
    }
    suffix
}

/// Print the hit rows, collapsing multiple hits on the SAME line into one row.
///
/// Purely presentational: `total` / `emitted` / pagination / JSON are the raw
/// counts and stay untouched. Grouping runs over whatever occurrences are in
/// the emitted page, so a page boundary splitting one line just yields two
/// grouped rows rather than a wrong count.
///
/// A decorative `# =========` banner scanned for an unanchored `=======`
/// produces ~10 hits on one line; ungrouped that is 10 near-identical rows per
/// banner, which buried the real conflict hunks in a 505-match sweep.
///
/// Rows only collapse when their trailing detail is identical too — a differing
/// resolved definition or enclosing symbol is evidence, never noise.
fn print_occurrence_rows(occurrences: &[LiteralOccurrence], include_ignored: bool) {
    let rows: Vec<(&str, usize, String)> = occurrences
        .iter()
        .map(|occ| {
            (
                occ.file.as_str(),
                occ.line,
                occurrence_detail_suffix(occ, include_ignored),
            )
        })
        .collect();
    for (start, len) in line_group_spans(&rows) {
        let occ = &occurrences[start];
        let extra: Vec<usize> = occurrences[start + 1..start + len]
            .iter()
            .map(|o| o.column)
            .collect();
        println!(
            "  {}:{}:{}  [{}]  {}{}{}",
            occ.file,
            occ.line,
            occ.column,
            occ.match_role.as_str(),
            occ.context,
            rows[start].2,
            more_cols_suffix(&extra)
        );
    }
}

/// Whether the zero-hit line is for `--regex` or default/`--literal`.
enum AbsenceMode {
    Regex,
    Literal,
}

/// Zero-hit human absence contract shared by regex and literal printers.
///
/// Absolute "absence is trustworthy" is forbidden for **repo-wide** queries
/// when the universe declares exclusion boundaries: that was a false
/// guarantee for gitignored / unindexed surfaces (e.g. generated FFI
/// bindings outside the snapshot). A resolved `--file` scope is absolute
/// for that one path.
fn print_zero_hit_absence(
    results: &OccurrenceResults,
    mode: AbsenceMode,
    looks_like_regex: bool,
    ctx: ZeroHitCtx<'_>,
) {
    println!(
        "  ({})",
        zero_hit_absence_text(results, mode, looks_like_regex, ctx)
    );
    if results
        .universe
        .exclusions
        .iter()
        .any(|entry| entry.kind == "untracked")
    {
        println!(
            "  (pass --include-untracked to scan fresh untracked files without a full rescan)"
        );
    }
}

fn named_zero_hit_exclusion(results: &OccurrenceResults, ctx: ZeroHitCtx<'_>) -> Option<String> {
    if let Some(hint) = file_scope_loctignore_hint(ctx.project_root, results.file_scope.as_ref()) {
        let requested = results
            .file_scope
            .as_ref()
            .map(|s| s.requested.as_str())
            .unwrap_or("");
        return Some(format!("excluded-by-.loctignore `{requested}` — {hint}"));
    }
    if results
        .file_scope
        .as_ref()
        .is_some_and(|scope| !scope.resolved)
    {
        let requested = results
            .file_scope
            .as_ref()
            .map(|s| s.requested.as_str())
            .unwrap_or("");
        let status = results
            .file_scope
            .as_ref()
            .map(|s| s.status)
            .unwrap_or("unresolved");
        return Some(format!(
            "unresolved file scope status={status} requested=`{requested}`"
        ));
    }
    if ctx.snapshot_stale {
        return Some("stale snapshot".to_string());
    }
    results
        .tests_skipped
        .filter(|&count| count > 0)
        .map(|count| format!("excluded {count} test occurrences"))
}

/// Detect regex metacharacters that strongly imply the caller meant a *pattern*
/// rather than a literal string. A lone `.` is deliberately EXCLUDED: it is
/// ambiguous (IP addresses like `100.64.0.1`, filenames like `package.json`) and
/// flagging it would flood every legitimate literal query with false warnings.
/// The 2026-06-21 private contributor feedback report draws exactly this line — the clean
/// `100.64.0.1` (dots only) versus the dangerous `100\.[0-9]+\.[0-9]+`
/// (backslash, character class, quantifier).
fn query_has_regex_metachars(query: &str) -> bool {
    query.chars().any(|c| {
        matches!(
            c,
            '\\' | '[' | ']' | '(' | ')' | '{' | '}' | '+' | '*' | '?' | '^' | '$' | '|'
        )
    })
}

fn query_global_options(global: &GlobalOptions) -> GlobalOptions {
    let mut scoped = global.clone();
    if !scoped.verbose {
        scoped.quiet = true;
    }
    scoped
}

/// Resolve the query for `find --literal` from a bare positional query,
/// `--symbol`, or the legacy `query` field. Literal mode takes exactly one.
fn literal_find_ident(opts: &FindOptions) -> Option<String> {
    opts.query
        .clone()
        .or_else(|| opts.queries.first().cloned())
        .or_else(|| opts.symbol.clone())
        .or_else(|| opts.similar.clone())
}

/// Expand find options into one or more exact-literal patterns (multi-arg + `A|B`).
fn literal_find_patterns(opts: &FindOptions) -> Vec<String> {
    let mut raw: Vec<String> = Vec::new();
    if !opts.queries.is_empty() {
        raw.extend(opts.queries.iter().cloned());
    } else if let Some(q) = opts.query.clone() {
        raw.push(q);
    } else if let Some(s) = opts.symbol.clone() {
        raw.push(s);
    } else if let Some(s) = opts.similar.clone() {
        raw.push(s);
    }
    if let Some(preset) = opts.preset {
        raw.insert(0, preset.expand("", false));
    }
    expand_literal_patterns(&raw)
}

/// Read every snapshot file's content (best-effort: skip unreadable files
/// silently — a binary/deleted file is simply not a literal match site).
///
/// Shared by `occurrences` and `find --literal` so both scan the exact same
/// bytes from the exact same file set — the contract that keeps their literal
/// results identical.
fn read_snapshot_contents(snapshot: &Snapshot, base: &Path) -> Vec<(String, String)> {
    let snapshot_root = snapshot
        .metadata
        .roots
        .first()
        .map(PathBuf::from)
        .filter(|path| path.is_dir());
    let mut contents: Vec<(String, String)> = Vec::new();
    for file in &snapshot.files {
        let resolved = snapshot_root
            .as_deref()
            .map(|root| resolve_path(root, &file.path))
            .filter(|path| path.exists())
            .unwrap_or_else(|| resolve_path(base, &file.path));
        if let Ok(text) = std::fs::read_to_string(&resolved) {
            contents.push((file.path.clone(), text));
        }
    }
    contents
}

struct UntrackedOverlay {
    count: usize,
    included: bool,
    scanned: usize,
    known: bool,
    /// N4 (round-2): first [`UNTRACKED_SAMPLE_CAP`] untracked paths - the
    /// list was already enumerated for the count, so naming it is free.
    sample: Vec<String>,
    /// Tracked non-AST config/infra paths loaded into this literal scan.
    text_universe_paths: HashSet<String>,
}

fn resolve_find_file_scope(
    requested: Option<&str>,
    snapshot: &Snapshot,
    contents: &[(String, String)],
) -> Option<FileScopeResolution> {
    requested.map(|selector| {
        FileScopeResolution::resolve(
            selector,
            snapshot
                .files
                .iter()
                .map(|file| file.path.as_str())
                .chain(contents.iter().map(|(path, _)| path.as_str())),
        )
    })
}

fn declare_find_snapshot_universe(
    results: &mut OccurrenceResults,
    snapshot: &Snapshot,
    file_scope: Option<&FileScopeResolution>,
    scan_scope: FileScope<'_>,
    text_universe_paths: &HashSet<String>,
) {
    let pre_scanned = results
        .scope
        .as_ref()
        .map_or(0, |stats| stats.files_scanned);
    results.declare_snapshot_universe(snapshot, scan_scope);
    if !file_scope.is_some_and(|scope| scope.resolved) {
        return;
    }
    let text_matches = text_universe_paths
        .iter()
        .filter(|path| scan_scope.matches(path))
        .count();
    if text_matches == 0 {
        return;
    }
    results.universe.indexed_files += text_matches;
    results.universe.scanned_files = pre_scanned.min(results.universe.indexed_files);
    results.universe.scan_complete =
        results.universe.scanned_files == results.universe.indexed_files;
    results.refresh_coverage_line();
}

fn apply_untracked_overlay(results: &mut OccurrenceResults, overlay: UntrackedOverlay) {
    if overlay.known {
        results.declare_untracked_overlay(
            overlay.count,
            overlay.included,
            overlay.scanned,
            overlay.sample,
        );
    }
}

/// Cap for the untracked path sample carried into universe accounting.
const UNTRACKED_SAMPLE_CAP: usize = 50;

/// Snapshot bytes plus optional in-memory untracked overlay.
///
/// Untracked files never mutate the snapshot. `--include-untracked` only
/// appends their contents to this scan.
fn read_literal_contents(
    snapshot: &Snapshot,
    base: &Path,
    include_untracked: bool,
) -> (Vec<(String, String)>, UntrackedOverlay) {
    let mut contents = read_snapshot_contents(snapshot, base);
    let snapshot_root = snapshot
        .metadata
        .roots
        .first()
        .map(PathBuf::from)
        .filter(|path| path.is_dir());
    let base_canon = base.canonicalize().unwrap_or_else(|_| base.to_path_buf());
    let subdir_prefix = snapshot_root.as_deref().and_then(|root| {
        let root_canon = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        if base_canon == root_canon {
            return None;
        }
        base_canon.strip_prefix(&root_canon).ok().and_then(|rel| {
            let norm = rel.to_string_lossy().replace('\\', "/");
            let trimmed = norm.trim_matches('/');
            (!trimmed.is_empty()).then(|| format!("{trimmed}/"))
        })
    });
    let text_root = if subdir_prefix.is_some() {
        snapshot_root.as_deref().unwrap_or(base)
    } else {
        base
    };
    let in_subdir = |rel: &str| -> bool {
        let Some(ref prefix) = subdir_prefix else {
            return true;
        };
        rel.starts_with(prefix) || rel == prefix.trim_end_matches('/')
    };
    // Tracked non-AST config/infra files (`*.conf`, `Caddyfile*`, `*.plist`,
    // ...) are part of the literal universe even though no analyzer indexes
    // them: `find --literal`, `occurrences` and `find --regex` all read through
    // this seam, so one append keeps their file sets identical.
    let snapshot_paths: HashSet<String> = snapshot
        .files
        .iter()
        .map(|file| {
            file.path
                .replace('\\', "/")
                .trim_start_matches("./")
                .to_string()
        })
        .collect();
    let text_files: Vec<(String, String)> =
        crate::text_universe::read_text_universe(text_root, &snapshot_paths)
            .into_iter()
            .filter(|(rel, _)| in_subdir(rel))
            .collect();
    let text_universe_paths: HashSet<String> =
        text_files.iter().map(|(rel, _)| rel.clone()).collect();
    contents.extend(text_files);
    let Some(paths) = crate::snapshot::git_untracked_source_paths(text_root) else {
        return (
            contents,
            UntrackedOverlay {
                count: 0,
                included: include_untracked,
                scanned: 0,
                known: false,
                sample: Vec::new(),
                text_universe_paths,
            },
        );
    };
    let indexed: HashSet<String> = snapshot
        .files
        .iter()
        .map(|file| {
            file.path
                .replace('\\', "/")
                .trim_start_matches("./")
                .to_string()
        })
        .collect();
    let extra: Vec<String> = paths
        .into_iter()
        .filter(|path| {
            let normalized = path.replace('\\', "/").trim_start_matches("./").to_string();
            in_subdir(&normalized) && !indexed.contains(&normalized)
        })
        .collect();
    let count = extra.len();
    // N4 (round-2): keep a capped sample of the untracked paths instead of
    // throwing the enumerated list away - universe accounting names them.
    let sample: Vec<String> = extra.iter().take(UNTRACKED_SAMPLE_CAP).cloned().collect();
    let mut scanned = 0;
    if include_untracked {
        for path in &extra {
            let resolved = resolve_path(text_root, path);
            if let Ok(text) = std::fs::read_to_string(&resolved) {
                contents.push((path.clone(), text));
                scanned += 1;
            }
        }
    }
    (
        contents,
        UntrackedOverlay {
            count,
            included: include_untracked,
            scanned,
            known: true,
            sample,
            text_universe_paths,
        },
    )
}

/// Resolve a snapshot-relative path against the scan root. Falls back to the
/// raw path if joining does not yield an existing file (e.g. already absolute).
fn resolve_path(base: &Path, rel: &str) -> PathBuf {
    let joined = base.join(rel);
    if joined.exists() {
        return joined;
    }
    let raw = PathBuf::from(rel);
    if raw.exists() {
        return raw;
    }
    joined
}

/// Run the shared report shaping, then — under `--paths-only` — collapse to
/// unique files. Paths-only must see the whole hit set, so occurrence paging
/// and count-only are bypassed and `offset`/`limit` move onto the file list.
fn shape_report(results: &mut OccurrenceResults, report: ReportOptions, paths_only: bool) {
    if !paths_only {
        results.apply_report(report);
        return;
    }
    results.apply_report(ReportOptions {
        group_by_file: report.group_by_file,
        count_only: false,
        offset: 0,
        limit: None,
    });
    results.apply_paths_only(report.offset, report.limit);
}

/// Mirror `files` / `files_page` at the top of a `find` JSON envelope so
/// `jq .files` works the same on `find` as on `occurrences` (whose payload is
/// the result object itself). Additive; nothing is written without paths-only.
fn attach_paths_only_json(payload: &mut serde_json::Value, results: &OccurrenceResults) {
    if let Some(files) = &results.files {
        payload["files"] = serde_json::json!(files);
        if let Some(page) = &results.files_page {
            payload["files_page"] = serde_json::json!(page);
        }
    }
}

fn occurrences_header(results: &OccurrenceResults) -> String {
    // The header names the mode the scan actually ran in. Calling a `--regex`
    // hit set "literal occurrences" would undo the very parity the flag adds.
    format!(
        "{} of '{}' ({} in {} file(s)) [source: {}]",
        if results.source == "regex" {
            "Regex occurrences"
        } else {
            "Literal occurrences"
        },
        results.query,
        results.total,
        results.files_matched,
        results.source
    )
}

fn literal_find_header(results: &OccurrenceResults) -> String {
    format!(
        "=== Literal Matches ({} in {} file(s)) [source: {}] ===",
        results.total, results.files_matched, results.source
    )
}

fn regex_find_header(pattern: &str, results: &OccurrenceResults) -> String {
    format!(
        "Regex matches of /{}/ ({} in {} file(s)) [source: regex]",
        pattern, results.total, results.files_matched
    )
}

/// Zero-hit tail of the `occurrences` human output, shared with paths-only.
fn print_human_zero_hit(results: &OccurrenceResults, ctx: ZeroHitCtx<'_>) {
    if results.source == "regex" {
        // A compiled pattern that matched nothing is a trustworthy absence;
        // the literal wording ("no exact occurrences") would understate it.
        print_zero_hit_absence(results, AbsenceMode::Regex, false, ctx);
    } else if results.file_scope.is_some() {
        print_zero_hit_absence(results, AbsenceMode::Literal, false, ctx);
    } else {
        print_no_exact_occurrences(results, "  ");
    }
    print_suggested_next(results);
}

/// `--paths-only` human output: the mode header and coverage accounting stay
/// (indented), then one unique matching path per line at column 0 — no
/// `:line:col`, no context. One renderer for find literal/regex and
/// occurrences so the shapes cannot drift apart.
fn print_paths_only(header: &str, results: &OccurrenceResults, zero_hit: impl FnOnce()) {
    println!("{header}");
    if !results.coverage_line.is_empty() {
        println!("  {}", results.coverage_line);
    }
    print_file_scope(results);
    if results.total == 0 {
        zero_hit();
        return;
    }
    let files = results.files.as_deref().unwrap_or_default();
    match &results.files_page {
        Some(page) => println!(
            "  paths-only: {} of {} matching file(s) (offset={}, limit={}){}",
            page.returned,
            results.files_matched,
            page.offset,
            page.limit,
            match page.next_offset {
                Some(next) => format!(", next_offset={next} (more available)"),
                None => " (final page)".to_string(),
            }
        ),
        None => println!(
            "  paths-only: {} matching file(s), {} occurrence(s)",
            files.len(),
            results.total
        ),
    }
    for file in files {
        println!("{file}");
    }
}

fn print_human(results: &OccurrenceResults, compact: bool, ctx: ZeroHitCtx<'_>) {
    if compact {
        print_compact(results, ctx);
        return;
    }
    println!("{}", occurrences_header(results));
    if !results.coverage_line.is_empty() {
        println!("  {}", results.coverage_line);
    }
    print_file_scope(results);
    if results.total == 0 {
        print_human_zero_hit(results, ctx);
        return;
    }
    print_file_rollup(results);
    print_page(results);
    print_role_summary(results);
    print_hit_shape(results);
    print_file_context(results);
    if results.slim {
        println!("  (occurrence list suppressed — count_only/slim)");
        print_suggested_next(results);
        return;
    }
    if print_grouped_summary(&results.occurrences) {
        print_rows_with_scope_collapse(&results.occurrences, false);
    } else {
        print_occurrence_rows(&results.occurrences, false);
    }
    print_suggested_next(results);
}

/// C: entity-first summary for the default (non-`--literal`) text output.
///
/// Prints ABOVE the existing flat per-hit rows rather than replacing them —
/// `--literal` never reaches `print_human`'s non-compact branch (it always
/// forces `compact: true`, see `handle_find_literal_command`), so this is
/// additive to the plain `occurrences` text output and never touches
/// `--literal`'s byte-for-byte contract.
fn print_grouped_summary(occurrences: &[LiteralOccurrence]) -> bool {
    let groups = group_by_entity(occurrences);
    // The rollup is where definitions and callers get told apart and where
    // test/docs noise collapses — a single resolved identity earns it just as
    // much as several (audit N05). Only a set that resolved nothing stays
    // flat: grouping unresolved hits under one fabricated header adds nothing.
    if !groups.iter().any(|group| group.symbol_id.is_some()) {
        return false;
    }
    println!("  by entity:");
    for group in &groups {
        print_grouped_entity_row(group);
    }
    true
}

/// Flat rows minus the scopes the entity rollup above already collapsed.
/// Test/docs hits stay counted (never silently dropped) and the note names
/// the spelling that prints every row.
fn print_rows_with_scope_collapse(occurrences: &[LiteralOccurrence], include_ignored: bool) {
    let shown: Vec<LiteralOccurrence> = occurrences
        .iter()
        .filter(|occ| {
            !matches!(
                occ.scope_classification,
                ScopeClassification::Test | ScopeClassification::Docs
            )
        })
        .cloned()
        .collect();
    print_occurrence_rows(&shown, include_ignored);
    let tests = occurrences
        .iter()
        .filter(|occ| occ.scope_classification == ScopeClassification::Test)
        .count();
    let docs = occurrences
        .iter()
        .filter(|occ| occ.scope_classification == ScopeClassification::Docs)
        .count();
    if tests + docs > 0 {
        let mut parts = Vec::new();
        if tests > 0 {
            parts.push(format!("{tests} test"));
        }
        if docs > 0 {
            parts.push(format!("{docs} docs"));
        }
        println!(
            "  ({} row(s) collapsed into the entity rollup above — `find --literal` prints every row)",
            parts.join(" + ")
        );
    }
}

fn print_grouped_entity_row(group: &GroupedEntity) {
    let mut collapsed = Vec::new();
    if group.test_count > 0 {
        collapsed.push(format!("{} test", group.test_count));
    }
    if group.docs_count > 0 {
        collapsed.push(format!("{} docs", group.docs_count));
    }
    if group.other_count > 0 {
        collapsed.push(format!("{} other", group.other_count));
    }
    let collapsed_suffix = if collapsed.is_empty() {
        String::new()
    } else {
        format!("  ({})", collapsed.join(", "))
    };
    println!(
        "    {}  [{} definition(s), {} production caller(s)]{}",
        group.label,
        group.definitions.len(),
        group.production_callers.len(),
        collapsed_suffix
    );
    for (file, line) in &group.definitions {
        println!("      {}:{}  [definition]", file, line);
    }
    for (file, line, role) in &group.production_callers {
        println!("      {}:{}  [{}]", file, line, role.as_str());
    }
}

fn print_compact(results: &OccurrenceResults, ctx: ZeroHitCtx<'_>) {
    print_file_scope(results);
    if results.total == 0 {
        if results.file_scope.is_some() {
            print_zero_hit_absence(results, AbsenceMode::Literal, false, ctx);
        } else {
            print_no_exact_occurrences(results, "");
        }
        return;
    }
    if results.slim {
        println!("occurrence list suppressed; total={}", results.total);
        return;
    }
    for occ in &results.occurrences {
        println!("{}:{} {}", occ.file, occ.line, occ.context);
    }
}

fn print_no_exact_occurrences(results: &OccurrenceResults, indent: &str) {
    if results.near_matches.is_empty() {
        println!("{}no exact occurrences of '{}'", indent, results.query);
        return;
    }
    let symbols = results
        .near_matches
        .iter()
        .map(|m| m.symbol.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    println!(
        "{}no exact occurrences of '{}'; near-matches: {}",
        indent, results.query, symbols
    );
}

fn print_file_scope(results: &OccurrenceResults) {
    let Some(scope) = &results.file_scope else {
        return;
    };
    let matches = if scope.matched_paths.is_empty() {
        "none".to_string()
    } else {
        scope.matched_paths.join(", ")
    };
    println!(
        "  file scope: requested='{}', status={}, resolved={}, indexed={}, matched={}",
        scope.requested, scope.status, scope.resolved, scope.indexed, matches
    );
}

/// Render the per-file occurrence rollup, when `group_by_file` populated it.
fn print_file_rollup(results: &OccurrenceResults) {
    if let Some(by_file) = &results.by_file {
        println!("  by file:");
        for fc in by_file {
            println!("    {:>5}  {}", fc.count, fc.file);
        }
    }
}

/// Render page metadata, when `limit`/`offset` pagination populated it.
fn print_page(results: &OccurrenceResults) {
    if let Some(page) = &results.page {
        match page.next_offset {
            Some(next) => println!(
                "  page: offset={}, limit={}, returned={}, next_offset={} (more available)",
                page.offset, page.limit, page.returned, next
            ),
            None => println!(
                "  page: offset={}, limit={}, returned={} (final page)",
                page.offset, page.limit, page.returned
            ),
        }
    }
}

/// Human output for `find --literal`: literal matches as the primary block,
/// then fuzzy suggestions in a clearly-labeled separate section that can never
/// be mistaken for evidence.
fn print_literal_find_human(
    query: &str,
    literal: &OccurrenceResults,
    fuzzy: &[FuzzySuggestion],
    ctx: ZeroHitCtx<'_>,
    entity_grouped: bool,
    symbol_context: Option<&find_context::SymbolContext>,
) {
    let looks_like_regex = query_has_regex_metachars(query);
    println!("{}", literal_find_header(literal));
    if let Some(context) = symbol_context {
        context.print(literal);
        return;
    }
    if !literal.coverage_line.is_empty() {
        println!("  {}", literal.coverage_line);
    }
    print_file_scope(literal);
    if literal.total == 0 {
        print_zero_hit_absence(literal, AbsenceMode::Literal, looks_like_regex, ctx);
    } else {
        if looks_like_regex {
            println!(
                "  (note: matched as an exact string; `--literal` does not evaluate regex metacharacters)"
            );
        }
        print_file_rollup(literal);
        print_page(literal);
        print_role_summary(literal);
        print_hit_shape(literal);
        print_file_context(literal);
        if literal.slim {
            println!("  (occurrence list suppressed — count_only/slim)");
        } else if entity_grouped && print_grouped_summary(&literal.occurrences) {
            // Default `find` is entity-first (recipe C / audit N05); the
            // explicit `--literal` spelling keeps the flat per-hit contract.
            print_rows_with_scope_collapse(&literal.occurrences, true);
        } else {
            print_occurrence_rows(&literal.occurrences, true);
        }
    }
    print_suggested_next(literal);

    // Fuzzy suggestions stay behind the glass: separate header, explicit
    // disclaimer, never folded into the literal block above.
    if !fuzzy.is_empty() {
        println!();
        println!(
            "=== Fuzzy Suggestions ({}) — NOT literal matches, hints only ===",
            fuzzy.len()
        );
        for s in fuzzy {
            match s.line {
                Some(line) => println!(
                    "  ~ {} (score {:.2}) in {}:{}  [source: {}]",
                    s.symbol, s.score, s.file, line, s.source
                ),
                None => println!(
                    "  ~ {} (score {:.2}) in {}  [source: {}]",
                    s.symbol, s.score, s.file, s.source
                ),
            }
        }
    }
}

fn print_suggested_next(results: &OccurrenceResults) {
    if results.suggested_next.is_empty() {
        return;
    }
    println!("  suggested next:");
    for suggestion in results.suggested_next.iter().take(NEXT_COMMANDS_MAX) {
        println!("    {} - {}", suggestion.command, suggestion.reason);
    }
    if let Some(tail) = more_tail(
        results
            .suggested_next
            .len()
            .saturating_sub(NEXT_COMMANDS_MAX),
        "suggestions",
        "pass --json for all of them",
    ) {
        println!("    {tail}");
    }
}

/// Render the definition-vs-callsite roll-up. One compact line so an agent sees
/// "is this mostly defined or mostly used here?" without walking every hit.
fn print_role_summary(results: &OccurrenceResults) {
    let Some(summary) = &results.role_summary else {
        return;
    };
    let mut parts = Vec::new();
    if summary.definitions > 0 {
        parts.push(format!("{} definition", summary.definitions));
    }
    if summary.references > 0 {
        parts.push(format!("{} reference", summary.references));
    }
    if summary.mutations > 0 {
        parts.push(format!("{} mutation", summary.mutations));
    }
    if summary.field_emissions > 0 {
        parts.push(format!("{} field emission", summary.field_emissions));
    }
    if summary.local_bindings > 0 {
        parts.push(format!("{} local binding", summary.local_bindings));
    }
    if summary.imports > 0 {
        parts.push(format!("{} import", summary.imports));
    }
    if summary.non_code > 0 {
        parts.push(format!("{} non-code", summary.non_code));
    }
    if summary.other > 0 {
        parts.push(format!("{} other", summary.other));
    }
    if parts.is_empty() {
        return;
    }
    print!("  roles: {}", parts.join(", "));
    if !summary.definition_files.is_empty() {
        print!("  (defs in: {})", summary.definition_files.join(", "));
    }
    println!();
}

/// Print the hit-set shape (single_writer / read_only / …) when present.
fn print_hit_shape(results: &OccurrenceResults) {
    let Some(shape) = &results.hit_shape else {
        return;
    };
    print!(
        "  shape: {}  (defs={}, writes={}, reads={}; authority={})",
        shape.label, shape.definitions, shape.writers, shape.readers, shape.authority
    );
    if let Some(note) = &shape.note {
        print!(" — {note}");
    }
    println!();
}

/// Render per-file importer/consumer context — the literal hit's blast radius.
fn print_file_context(results: &OccurrenceResults) {
    if results.file_context.is_empty() {
        return;
    }
    println!("  file context:");
    for ctx in &results.file_context {
        let mut line = format!(
            "    {} ({} hit{}, {})",
            ctx.file,
            ctx.hits,
            if ctx.hits == 1 { "" } else { "s" },
            ctx.scope_classification.as_str()
        );
        if !ctx.imported_by.is_empty() {
            line.push_str(&format!(
                "  consumers: {}",
                inline_top(&ctx.imported_by, INLINE_LIST_MAX)
            ));
        }
        if !ctx.imports.is_empty() {
            line.push_str(&format!(
                "  deps: {}",
                inline_top(&ctx.imports, INLINE_LIST_MAX)
            ));
        }
        if ctx.truncated {
            line.push_str("  (…truncated)");
        }
        println!("{}", line);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AbsenceMode, ZeroHitCtx, line_group_spans, more_cols_suffix, query_has_regex_metachars,
        rewrite_unresolved_file_scope_coverage, zero_hit_absence_text,
    };
    use crate::analyzer::occurrences::{FileScopeResolution, ScanOptions, scan_files_with_scope};

    #[test]
    fn banner_line_hits_collapse_into_one_row() {
        // The 505-match sweep: an unanchored `=======` matched every 7th column
        // of a decorative `# =========` banner, so ONE line produced 10 rows.
        // Grouping renders it as one row plus an honest `+9 more` tail.
        let banner_cols: Vec<usize> = (0..10).map(|i| 3 + i * 7).collect();
        let keys: Vec<(&str, usize, String)> = banner_cols
            .iter()
            .map(|_| ("docs/banner.md", 5, String::new()))
            .collect();

        let spans = line_group_spans(&keys);
        assert_eq!(spans, vec![(0, 10)], "one line must be one group");

        let tail = more_cols_suffix(&banner_cols[1..]);
        assert_eq!(tail, " (+9 more at cols 10,17,24,31,38,…)");
    }

    #[test]
    fn line_group_spans_splits_on_line_file_and_detail_changes() {
        // Different lines never merge…
        let keys = [
            ("a.rs", 1, String::new()),
            ("a.rs", 1, String::new()),
            ("a.rs", 2, String::new()),
            ("b.rs", 2, String::new()),
        ];
        assert_eq!(line_group_spans(&keys), vec![(0, 2), (2, 1), (3, 1)]);

        // …and neither do same-line hits whose trailing detail differs: a
        // differing resolved definition is evidence, not noise.
        let mixed = [
            ("a.rs", 7, "  => mod::Alpha".to_string()),
            ("a.rs", 7, "  => mod::Beta".to_string()),
        ];
        assert_eq!(line_group_spans(&mixed), vec![(0, 1), (1, 1)]);

        let empty: [(&str, usize, String); 0] = [];
        assert!(line_group_spans(&empty).is_empty());
    }

    #[test]
    fn apply_occurrence_filters_keeps_file_and_language_and_drops_context() {
        use crate::analyzer::occurrences::{FileContext, ScopeClassification, scan_files};

        let mut results = scan_files(
            [
                ("src/a.rs", "let cache_key = 1;\n"),
                ("src/b.ts", "const cache_key = 1;\n"),
                ("src/c.py", "cache_key = 1\n"),
            ],
            "cache_key",
        );
        assert_eq!(results.total, 3);
        results.file_context = results
            .occurrences
            .iter()
            .map(|hit| FileContext {
                file: hit.file.clone(),
                scope_classification: ScopeClassification::Production,
                hits: 1,
                imported_by: Vec::new(),
                imports: Vec::new(),
                truncated: false,
            })
            .collect();

        let mut untouched = results.clone();
        super::apply_occurrence_filters(&mut untouched, &[], &[], false);
        assert_eq!(untouched.total, 3);
        assert_eq!(untouched.file_context.len(), 3);

        let mut by_file = results.clone();
        super::apply_occurrence_filters(&mut by_file, &["b.ts".to_string()], &[], false);
        assert_eq!(by_file.total, 1);
        assert!(
            by_file
                .occurrences
                .iter()
                .all(|hit| hit.file.ends_with("b.ts"))
        );
        assert_eq!(by_file.file_context.len(), 1);

        let mut by_lang = results.clone();
        super::apply_occurrence_filters(&mut by_lang, &[], &["typescript".to_string()], false);
        assert_eq!(by_lang.total, 1);
        assert!(by_lang.occurrences[0].file.ends_with(".ts"));

        super::apply_occurrence_filters(&mut results, &[], &[], true);
        assert_eq!(results.total, 3);
        assert!(results.file_context.is_empty());
    }

    #[test]
    fn more_cols_suffix_reports_full_count_even_when_columns_are_elided() {
        assert_eq!(more_cols_suffix(&[]), "");
        assert_eq!(more_cols_suffix(&[12]), " (+1 more at cols 12)");
        // Exactly the cap: every column named, no ellipsis.
        assert_eq!(
            more_cols_suffix(&[1, 2, 3, 4, 5]),
            " (+5 more at cols 1,2,3,4,5)"
        );
        // Over the cap: count stays truthful, the list is what gets cut.
        assert_eq!(
            more_cols_suffix(&[1, 2, 3, 4, 5, 6, 7]),
            " (+7 more at cols 1,2,3,4,5,…)"
        );
    }

    #[test]
    fn regex_metachars_flag_pattern_queries_but_not_plain_literals() {
        // Regression for the 2026-06-21 private contributor feedback report: `--literal` must not
        // claim a "trustworthy absence" for a query it could only exact-match.
        // Pattern-shaped queries (the dangerous false-clean case) must flag true.
        for pattern in [
            r"100\.[0-9]+\.[0-9]+",
            r"/Users/[^/]+/",
            "foo|bar",
            "key.*path",
            "a+b",
            "(group)",
            "name$",
            "^anchor",
        ] {
            assert!(
                query_has_regex_metachars(pattern),
                "pattern-shaped query {pattern:?} must be flagged as regex-like"
            );
        }

        // Plain literals — including dotted IPs/filenames — must NOT flag, or the
        // warning floods every legitimate literal search. This is the exact line
        // the report drew: clean `100.64.0.1` vs dangerous `100\.[0-9]+`.
        for literal in [
            "100.64.0.1",
            "package.json",
            "run_agent_send_with_fallback",
            "BUNDLE_JUNK_EXCLUDES",
            "loctree-mcp",
            "--version",
        ] {
            assert!(
                !query_has_regex_metachars(literal),
                "plain literal {literal:?} must not be flagged as regex-like"
            );
        }
    }

    #[test]
    fn w1_01_zero_hit_names_loctignore_exclusion() {
        // G-LITERAL-SCOPE-BLIND / G-DOCS-IGNORE: a zero-hit on a path that
        // exists but is parked by .loctignore must name that path, not hide
        // behind generic outside_snapshot / "absence is trustworthy".
        let tmp = tempfile::tempdir().expect("tmp");
        let root = tmp.path();
        std::fs::create_dir_all(root.join("ignored_w1_01")).expect("mkdir ignored");
        std::fs::write(
            root.join("ignored_w1_01/secret.rs"),
            "TOKEN_W1_01_IGNORED\n",
        )
        .expect("write ignored");
        std::fs::create_dir_all(root.join("src")).expect("mkdir src");
        std::fs::write(root.join("src/lib.rs"), "fn main() {}\n").expect("write src");
        std::fs::write(root.join(".loctignore"), "ignored_w1_01/\n").expect("loctignore");

        let ignored_scope = FileScopeResolution::resolve("ignored_w1_01", ["src/lib.rs"]);
        assert!(!ignored_scope.resolved);
        assert_eq!(ignored_scope.status, "unresolved");

        let mut results = scan_files_with_scope(
            [("src/lib.rs", "fn main() {}\n")],
            "TOKEN_W1_01_IGNORED",
            ScanOptions::default(),
            ignored_scope.scan_scope(),
        );
        results.file_scope = Some(ignored_scope);
        rewrite_unresolved_file_scope_coverage(&mut results);
        assert!(
            !results.coverage_line.contains("scanned 0 of 0"),
            "excluded scope must not look like an empty universe, got: {}",
            results.coverage_line
        );
        assert!(
            results.coverage_line.contains("unresolved"),
            "coverage must name unresolved, got: {}",
            results.coverage_line
        );

        let text = zero_hit_absence_text(
            &results,
            AbsenceMode::Literal,
            false,
            ZeroHitCtx {
                project_root: Some(root),
                snapshot_stale: false,
            },
        );
        assert!(
            text.contains("excluded-by-.loctignore"),
            "must name .loctignore exclusion, got: {text}"
        );
        assert!(
            text.contains("`ignored_w1_01`"),
            "must name the excluded path, got: {text}"
        );
        assert!(
            !text.contains("outside_snapshot"),
            "must not fall back to generic outside_snapshot, got: {text}"
        );

        let missing = FileScopeResolution::resolve("no/such/dir", ["src/lib.rs"]);
        results.file_scope = Some(missing);
        rewrite_unresolved_file_scope_coverage(&mut results);
        assert!(
            !results.coverage_line.contains("scanned 0 of 0"),
            "missing scope must not look like 0 of 0, got: {}",
            results.coverage_line
        );
        let unresolved_text = zero_hit_absence_text(
            &results,
            AbsenceMode::Literal,
            false,
            ZeroHitCtx {
                project_root: Some(root),
                snapshot_stale: false,
            },
        );
        assert!(
            unresolved_text.contains("unresolved"),
            "missing scope must name unresolved, not 0 of 0, got: {unresolved_text}"
        );
        assert!(
            unresolved_text.contains("`no/such/dir`"),
            "must name the requested path, got: {unresolved_text}"
        );

        let stale_text = zero_hit_absence_text(
            &results,
            AbsenceMode::Literal,
            false,
            ZeroHitCtx {
                project_root: Some(root),
                snapshot_stale: true,
            },
        );
        assert!(
            stale_text.contains("stale"),
            "stale snapshot must be named, got: {stale_text}"
        );
        assert!(
            stale_text.contains("interpreted_as:"),
            "zero-hit must name query interpretation, got: {stale_text}"
        );
    }

    #[test]
    fn w3_01_pipe_query_reports_interpretation() {
        let mut results = scan_files_with_scope(
            [("src/lib.rs", "fn present() {}\n")],
            "absent_term",
            ScanOptions::default(),
            crate::analyzer::occurrences::FileScope::default(),
        );
        results.match_mode = crate::analyzer::occurrences::MatchMode::MultiLiteral;
        let text =
            zero_hit_absence_text(&results, AbsenceMode::Literal, false, ZeroHitCtx::default());
        assert!(
            text.contains("interpreted_as: multi_literal"),
            "zero-hit must name multi_literal interpretation, got: {text}"
        );
    }

    fn git_init_with_file(root: &std::path::Path, rel: &str, body: &str) {
        let parent = std::path::PathBuf::from(rel);
        let parent = parent.parent().unwrap_or(root);
        std::fs::create_dir_all(root.join(parent)).unwrap();
        std::fs::write(root.join(rel), body).unwrap();
        let run = |args: &[&str]| {
            let out = std::process::Command::new("git")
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

    /// W2-01: tracked `.kdl` layouts must land in the snapshot so literal
    /// find and slice can see executable argv they carry.
    #[test]
    #[serial_test::serial]
    fn w2_01_kdl_files_indexed() {
        let (_cache_dir, _cache_env) = crate::snapshot::test_env::isolated_cache();
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        git_init_with_file(
            root,
            "layout.kdl",
            "layout W2_01_KDL_LAYOUT_ARGV {\n    argv \"cargo test\"\n}\n",
        );

        let snapshot = super::load_or_create_query_snapshot_for_roots(
            std::slice::from_ref(&root.to_path_buf()),
            &super::query_global_options(&super::GlobalOptions {
                quiet: true,
                force_non_git: false,
                ..Default::default()
            }),
        )
        .expect("scan fixture with tracked layout.kdl");
        assert!(
            snapshot
                .files
                .iter()
                .any(|file| file.path.ends_with("layout.kdl")),
            "tracked layout.kdl must be in the snapshot; files={:?}",
            snapshot
                .files
                .iter()
                .map(|file| file.path.as_str())
                .collect::<Vec<_>>()
        );

        let (contents, overlay) = super::read_literal_contents(&snapshot, root, false);
        assert!(overlay.known);
        let borrowed: Vec<(&str, &str)> = contents
            .iter()
            .map(|(path, text)| (path.as_str(), text.as_str()))
            .collect();
        let mut hits = crate::analyzer::occurrences::scan_files_with(
            borrowed,
            "W2_01_KDL_LAYOUT_ARGV",
            crate::analyzer::occurrences::ScanOptions::default(),
        );
        hits.declare_snapshot_universe(
            &snapshot,
            crate::analyzer::occurrences::FileScope::default(),
        );
        super::apply_untracked_overlay(&mut hits, overlay);
        assert!(
            hits.total > 0,
            "find --literal must see the token in tracked layout.kdl; coverage={}",
            hits.coverage_line
        );
        assert!(
            hits.occurrences
                .iter()
                .any(|hit| hit.file.ends_with("layout.kdl")),
            "literal hit must name layout.kdl; got {:?}",
            hits.occurrences
                .iter()
                .map(|hit| hit.file.as_str())
                .collect::<Vec<_>>()
        );

        let slice = crate::slicer::HolographicSlice::from_path(
            &snapshot,
            "layout.kdl",
            &crate::slicer::SliceConfig::default(),
        )
        .expect("slice must bind tracked layout.kdl");
        assert!(
            slice
                .core
                .iter()
                .any(|file| file.path.ends_with("layout.kdl")),
            "slice core must include layout.kdl; target={}",
            slice.target
        );
    }

    /// W2-01: a fresh untracked source file is invisible to literal find
    /// until `--include-untracked`; coverage must keep indexed vs untracked
    /// distinct, and the zero-hit path must name the flag.
    #[test]
    #[serial_test::serial]
    fn w2_01_include_untracked_finds_new_file() {
        let (_cache_dir, _cache_env) = crate::snapshot::test_env::isolated_cache();
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        git_init_with_file(root, "src/lib.rs", "pub fn already_indexed() {}\n");

        let snapshot = super::load_or_create_query_snapshot_for_roots(
            std::slice::from_ref(&root.to_path_buf()),
            &super::query_global_options(&super::GlobalOptions {
                quiet: true,
                force_non_git: false,
                ..Default::default()
            }),
        )
        .expect("scan seed");
        let indexed = snapshot.files.len();
        assert!(indexed > 0, "seed src/lib.rs must be indexed");

        std::fs::write(
            root.join("src/fresh.rs"),
            "pub fn W2_01_UNTRACKED_TOKEN() {}\n",
        )
        .unwrap();

        let (contents, overlay) = super::read_literal_contents(&snapshot, root, false);
        assert!(overlay.known);
        assert!(
            overlay.count >= 1,
            "git must report the untracked .rs file; count={}",
            overlay.count
        );
        assert!(!overlay.included);
        let borrowed: Vec<(&str, &str)> = contents
            .iter()
            .map(|(path, text)| (path.as_str(), text.as_str()))
            .collect();
        let mut hidden = crate::analyzer::occurrences::scan_files_with(
            borrowed,
            "W2_01_UNTRACKED_TOKEN",
            crate::analyzer::occurrences::ScanOptions::default(),
        );
        hidden.declare_snapshot_universe(
            &snapshot,
            crate::analyzer::occurrences::FileScope::default(),
        );
        let untracked_count = overlay.count;
        super::apply_untracked_overlay(&mut hidden, overlay);
        assert_eq!(
            hidden.total, 0,
            "without --include-untracked the fresh file must be a zero-hit"
        );
        assert!(
            hidden
                .suggested_next
                .iter()
                .any(|next| next.command.contains("--include-untracked")),
            "zero-hit must suggest --include-untracked; got {:?}",
            hidden.suggested_next
        );
        assert!(
            hidden.coverage_line.contains("untracked="),
            "coverage must distinguish untracked from indexed; line={}",
            hidden.coverage_line
        );
        assert_eq!(
            hidden.universe.indexed_files, indexed,
            "indexed universe must not absorb the untracked file"
        );
        assert_eq!(hidden.universe.untracked.files, Some(untracked_count));
        assert!(
            hidden.universe.scan_complete,
            "scan_complete is an indexed-universe claim and must stay true"
        );

        let (included_contents, included_overlay) =
            super::read_literal_contents(&snapshot, root, true);
        assert!(included_overlay.included);
        let included_borrowed: Vec<(&str, &str)> = included_contents
            .iter()
            .map(|(path, text)| (path.as_str(), text.as_str()))
            .collect();
        let mut shown = crate::analyzer::occurrences::scan_files_with(
            included_borrowed,
            "W2_01_UNTRACKED_TOKEN",
            crate::analyzer::occurrences::ScanOptions::default(),
        );
        shown.declare_snapshot_universe(
            &snapshot,
            crate::analyzer::occurrences::FileScope::default(),
        );
        let included_count = included_overlay.count;
        super::apply_untracked_overlay(&mut shown, included_overlay);
        assert!(
            shown.total > 0,
            "with --include-untracked the fresh token must hit; coverage={}",
            shown.coverage_line
        );
        assert!(
            shown
                .occurrences
                .iter()
                .any(|hit| hit.file.contains("fresh.rs")),
            "hit must name the untracked file; got {:?}",
            shown
                .occurrences
                .iter()
                .map(|hit| hit.file.as_str())
                .collect::<Vec<_>>()
        );
        assert_eq!(
            shown.universe.indexed_files, indexed,
            "including untracked must not rewrite indexed_files"
        );
        assert_eq!(shown.universe.untracked.files, Some(included_count));
        assert!(
            shown.universe.scan_complete,
            "indexed scan_complete must stay true after the overlay"
        );
        assert!(
            shown.coverage_line.contains("untracked="),
            "coverage must still name untracked after include; line={}",
            shown.coverage_line
        );
    }
}
