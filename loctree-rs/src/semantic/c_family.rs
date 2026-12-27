//! C-family runtime dispatch idioms (Swift / ObjC) layered on top of the
//! build-free symbol graph.
//!
//! This module deliberately stays heuristic: NotificationCenter and selector
//! dispatch are paired by static literal/name text only. No KVO,
//! `performSelector`, storyboard/XIB, or compiler-index inference is attempted.

use crate::symbols::{
    Confidence, LanguageId, SymbolEdge, SymbolEdgeKind, SymbolEngineRun, SymbolGraph, SymbolId,
    SymbolKind, SymbolNode, SymbolProvenance, SymbolVisibility, TextRange,
};
use crate::types::FileAnalysis;
use once_cell::sync::Lazy;
use regex::Regex;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

/// Enrich the merged snapshot symbol graph with Swift/ObjC runtime dispatch
/// edges discovered from static source idioms.
pub(crate) fn enrich_symbol_graph(
    graph: &mut SymbolGraph,
    files: &[FileAnalysis],
    roots: &[PathBuf],
) {
    let before = graph.edges.len();

    for file in files {
        let Some(language) = language_for_path(&file.path) else {
            continue;
        };
        let Some(source_path) = resolve_source_path(&file.path, roots) else {
            continue;
        };
        let Ok(source) = crate::fs_utils::read_source_file(&source_path) else {
            continue;
        };
        enrich_source(graph, &file.path, language, &source);
    }

    enrich_bridging_and_c_abi_edges(graph, files, roots);

    let added = graph.edges.len().saturating_sub(before);
    if added > 0 {
        if let Some(run) = graph
            .engines
            .iter_mut()
            .find(|run| run.engine == SymbolProvenance::Heuristic && run.tool_version.is_none())
        {
            run.symbol_count = graph
                .symbols
                .iter()
                .filter(|node| node.provenance == SymbolProvenance::Heuristic)
                .count();
        } else {
            graph.engines.push(SymbolEngineRun {
                engine: SymbolProvenance::Heuristic,
                symbol_count: graph
                    .symbols
                    .iter()
                    .filter(|node| node.provenance == SymbolProvenance::Heuristic)
                    .count(),
                occurrence_count: 0,
                tool_version: None,
            });
        }
    }
}

fn enrich_source(graph: &mut SymbolGraph, file: &str, language: LanguageId, source: &str) {
    let constants = objc_notification_constants(source);
    let hits = match language {
        LanguageId::Swift => swift_hits(file, source),
        LanguageId::ObjC | LanguageId::ObjCpp => objc_hits(file, source, &constants),
        LanguageId::C | LanguageId::Cpp => Vec::new(),
    };
    let mut node_ids: HashSet<String> = graph
        .symbols
        .iter()
        .map(|symbol| symbol.id.as_str().to_string())
        .collect();
    let mut edge_ids: HashSet<(String, String, SymbolEdgeKind)> = graph
        .edges
        .iter()
        .map(|edge| {
            (
                edge.from.as_str().to_string(),
                edge.to.as_str().to_string(),
                edge.kind,
            )
        })
        .collect();

    for hit in hits {
        let source_id = SymbolId::new(format!(
            "{file}::runtime::{kind}::{line}::{name}",
            kind = hit.source_kind,
            line = hit.line,
            name = stable_fragment(&hit.name)
        ));
        let target_id = SymbolId::new(format!(
            "runtime::{kind}::{name}",
            kind = hit.target_kind,
            name = stable_fragment(&hit.name)
        ));

        push_node(
            graph,
            &mut node_ids,
            SymbolNode {
                id: source_id.clone(),
                language,
                kind: SymbolKind::Other(hit.source_kind.to_string()),
                name: format!("{} {}", hit.source_kind, hit.name),
                qualified_name: None,
                module: None,
                usr: None,
                file: Some(PathBuf::from(file)),
                range: Some(line_range(source, hit.line)),
                signature: None,
                visibility: Some(SymbolVisibility::Unknown),
                provenance: SymbolProvenance::Heuristic,
            },
        );
        push_node(
            graph,
            &mut node_ids,
            SymbolNode {
                id: target_id.clone(),
                language,
                kind: SymbolKind::Other(hit.target_kind.to_string()),
                name: hit.name.clone(),
                qualified_name: None,
                module: None,
                usr: None,
                file: None,
                range: None,
                signature: None,
                visibility: Some(SymbolVisibility::Unknown),
                provenance: SymbolProvenance::Heuristic,
            },
        );
        push_edge(
            graph,
            &mut edge_ids,
            SymbolEdge {
                from: source_id,
                to: target_id,
                kind: hit.edge_kind,
                provenance: SymbolProvenance::Heuristic,
                confidence: Confidence::Heuristic,
            },
        );
    }
}

#[derive(Debug, Clone)]
struct RuntimeHit {
    line: usize,
    name: String,
    edge_kind: SymbolEdgeKind,
    source_kind: &'static str,
    target_kind: &'static str,
}

fn swift_hits(file: &str, source: &str) -> Vec<RuntimeHit> {
    let mut hits = Vec::new();
    for (idx, _) in source.match_indices(".post") {
        if is_line_comment(source, idx) {
            continue;
        }
        let window = call_window(source, idx, 6);
        if (window.contains("NotificationCenter") || window.contains("name:"))
            && let Some(name) = extract_argument_name(window, &["name:"])
        {
            hits.push(RuntimeHit {
                line: line_number(source, idx),
                name,
                edge_kind: SymbolEdgeKind::NotificationEmit,
                source_kind: "notification_emit_site",
                target_kind: "notification",
            });
        }
    }
    for (idx, _) in source.match_indices("addObserver") {
        if is_line_comment(source, idx) {
            continue;
        }
        let window = call_window(source, idx, 8);
        if let Some(name) = extract_argument_name(window, &["forName:", "name:"]) {
            hits.push(RuntimeHit {
                line: line_number(source, idx),
                name,
                edge_kind: SymbolEdgeKind::NotificationObserve,
                source_kind: "notification_observe_site",
                target_kind: "notification",
            });
        }
    }
    for (idx, _) in source.match_indices("publisher") {
        if is_line_comment(source, idx) {
            continue;
        }
        let window = call_window(source, idx, 6);
        if let Some(name) = extract_argument_name(window, &["for:"]) {
            hits.push(RuntimeHit {
                line: line_number(source, idx),
                name,
                edge_kind: SymbolEdgeKind::NotificationObserve,
                source_kind: "notification_observe_site",
                target_kind: "notification",
            });
        }
    }
    dedupe_hits(file, hits)
}

fn objc_hits(file: &str, source: &str, constants: &HashMap<String, String>) -> Vec<RuntimeHit> {
    let mut hits = Vec::new();

    for (idx, _) in source.match_indices("postNotificationName:") {
        if is_line_comment(source, idx) {
            continue;
        }
        let window = call_window(source, idx, 4);
        if let Some(name) = extract_argument_name(window, &["postNotificationName:"])
            .map(|name| resolve_objc_constant(&name, constants))
        {
            hits.push(RuntimeHit {
                line: line_number(source, idx),
                name,
                edge_kind: SymbolEdgeKind::NotificationEmit,
                source_kind: "notification_emit_site",
                target_kind: "notification",
            });
        }
    }
    for (idx, _) in source.match_indices("addObserver") {
        if is_line_comment(source, idx) {
            continue;
        }
        let window = call_window(source, idx, 8);
        if let Some(name) = extract_argument_name(window, &["name:"])
            .map(|name| resolve_objc_constant(&name, constants))
        {
            hits.push(RuntimeHit {
                line: line_number(source, idx),
                name,
                edge_kind: SymbolEdgeKind::NotificationObserve,
                source_kind: "notification_observe_site",
                target_kind: "notification",
            });
        }
        hits.extend(selector_hits(file, source, idx, window));
    }
    for (idx, _) in source.match_indices("addTarget") {
        if is_line_comment(source, idx) {
            continue;
        }
        let window = call_window(source, idx, 8);
        hits.extend(selector_hits(file, source, idx, window));
    }

    dedupe_hits(file, hits)
}

fn selector_hits(_file: &str, source: &str, idx: usize, window: &str) -> Vec<RuntimeHit> {
    let mut hits = Vec::new();
    if !window.contains("@selector(") {
        return hits;
    }
    let mut remaining = window;
    while let Some(selector_idx) = remaining.find("@selector(") {
        let after = &remaining[selector_idx + "@selector(".len()..];
        if let Some(end) = after.find(')') {
            let selector = after[..end].trim();
            if !selector.is_empty() {
                hits.push(RuntimeHit {
                    line: line_number(source, idx),
                    name: selector.to_string(),
                    edge_kind: SymbolEdgeKind::SelectorMessage,
                    source_kind: "selector_message_site",
                    target_kind: "selector",
                });
            }
            remaining = &after[end + 1..];
        } else {
            break;
        }
    }
    hits
}

fn objc_notification_constants(source: &str) -> HashMap<String, String> {
    let mut constants = HashMap::new();
    for line in source.lines() {
        if !line.contains("NSString") || !line.contains('=') || !line.contains("@\"") {
            continue;
        }
        let Some((left, right)) = line.split_once('=') else {
            continue;
        };
        let Some(name) = left
            .split(|ch: char| ch.is_whitespace() || ch == '*')
            .rfind(|part| !part.is_empty())
        else {
            continue;
        };
        if let Some(value) = parse_quoted_literal(right) {
            constants.insert(name.to_string(), value);
        }
    }
    constants
}

fn extract_argument_name(window: &str, labels: &[&str]) -> Option<String> {
    labels.iter().find_map(|label| {
        let label_idx = window.find(label)?;
        let expr = argument_expr(&window[label_idx + label.len()..]);
        normalize_dispatch_name(expr)
    })
}

fn argument_expr(input: &str) -> &str {
    let trimmed = input.trim_start();
    let end = trimmed
        .char_indices()
        .find_map(|(idx, ch)| matches!(ch, ',' | ')' | ']' | '\n').then_some(idx))
        .unwrap_or(trimmed.len());
    trimmed[..end].trim()
}

fn normalize_dispatch_name(expr: &str) -> Option<String> {
    let expr = expr.trim();
    if expr.is_empty() || expr == "nil" || expr == "NULL" {
        return None;
    }
    if let Some(value) = parse_quoted_literal(expr) {
        return Some(value);
    }
    if let Some(rest) = expr.strip_prefix("Notification.Name.") {
        return Some(format!(".{}", take_identifier(rest)?));
    }
    if let Some(rest) = expr.strip_prefix(".") {
        return Some(format!(".{}", take_identifier(rest)?));
    }
    Some(take_dispatch_token(expr)?.to_string())
}

fn parse_quoted_literal(input: &str) -> Option<String> {
    let start = input.find('"')? + 1;
    let rest = &input[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

fn resolve_objc_constant(name: &str, constants: &HashMap<String, String>) -> String {
    constants
        .get(name)
        .cloned()
        .unwrap_or_else(|| name.to_string())
}

fn take_identifier(input: &str) -> Option<&str> {
    let end = input
        .char_indices()
        .find_map(|(idx, ch)| (!(ch.is_alphanumeric() || ch == '_' || ch == ':')).then_some(idx))
        .unwrap_or(input.len());
    (end > 0).then_some(&input[..end])
}

fn take_dispatch_token(input: &str) -> Option<&str> {
    let end = input
        .char_indices()
        .find_map(|(idx, ch)| {
            (!(ch.is_alphanumeric() || ch == '_' || ch == ':' || ch == '.')).then_some(idx)
        })
        .unwrap_or(input.len());
    (end > 0).then_some(&input[..end])
}

fn call_window(source: &str, start: usize, max_lines: usize) -> &str {
    let mut lines = 0usize;
    for (idx, ch) in source[start..].char_indices() {
        if ch == '\n' {
            lines += 1;
            if lines >= max_lines {
                return &source[start..start + idx];
            }
        }
    }
    &source[start..]
}

fn line_number(source: &str, byte_idx: usize) -> usize {
    source[..byte_idx]
        .bytes()
        .filter(|byte| *byte == b'\n')
        .count()
        + 1
}

fn is_line_comment(source: &str, byte_idx: usize) -> bool {
    let line_start = source[..byte_idx]
        .rfind('\n')
        .map(|idx| idx + 1)
        .unwrap_or(0);
    source[line_start..byte_idx].trim_start().starts_with("//")
}

fn line_range(source: &str, line: usize) -> TextRange {
    let mut start_byte = 0usize;
    let mut current_line = 1usize;
    for (idx, byte) in source.bytes().enumerate() {
        if current_line == line {
            start_byte = idx;
            break;
        }
        if byte == b'\n' {
            current_line += 1;
        }
    }
    let end_byte = source[start_byte..]
        .find('\n')
        .map(|idx| start_byte + idx)
        .unwrap_or(source.len());
    TextRange {
        start_byte,
        end_byte,
        start_line: line,
        start_col: 1,
        end_line: line,
        end_col: end_byte.saturating_sub(start_byte) + 1,
    }
}

fn dedupe_hits(_file: &str, hits: Vec<RuntimeHit>) -> Vec<RuntimeHit> {
    let mut seen = HashSet::new();
    hits.into_iter()
        .filter(|hit| seen.insert((hit.line, hit.name.clone(), hit.edge_kind)))
        .collect()
}

fn push_node(graph: &mut SymbolGraph, seen: &mut HashSet<String>, node: SymbolNode) {
    if seen.insert(node.id.as_str().to_string()) {
        graph.symbols.push(node);
    }
}

fn push_edge(
    graph: &mut SymbolGraph,
    seen: &mut HashSet<(String, String, SymbolEdgeKind)>,
    edge: SymbolEdge,
) {
    let key = (
        edge.from.as_str().to_string(),
        edge.to.as_str().to_string(),
        edge.kind,
    );
    if seen.insert(key) {
        graph.edges.push(edge);
    }
}

fn stable_fragment(name: &str) -> String {
    name.chars()
        .map(|ch| {
            if ch.is_alphanumeric() || ch == '_' || ch == ':' || ch == '.' {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

fn language_for_path(path: &str) -> Option<LanguageId> {
    match Path::new(path).extension().and_then(|ext| ext.to_str()) {
        Some("swift") => Some(LanguageId::Swift),
        Some("m") | Some("h") => Some(LanguageId::ObjC),
        Some("mm") => Some(LanguageId::ObjCpp),
        _ => None,
    }
}

fn resolve_source_path(path: &str, roots: &[PathBuf]) -> Option<PathBuf> {
    let raw = PathBuf::from(path);
    if raw.is_absolute() && raw.exists() {
        return Some(raw);
    }
    roots
        .iter()
        .map(|root| root.join(path))
        .find(|candidate| candidate.exists())
}

fn enrich_bridging_and_c_abi_edges(
    graph: &mut SymbolGraph,
    files: &[FileAnalysis],
    roots: &[PathBuf],
) {
    let mut node_ids: HashSet<String> = graph
        .symbols
        .iter()
        .map(|s| s.id.as_str().to_string())
        .collect();
    let mut edge_ids: HashSet<(String, String, SymbolEdgeKind)> = graph
        .edges
        .iter()
        .map(|e| {
            (
                e.from.as_str().to_string(),
                e.to.as_str().to_string(),
                e.kind,
            )
        })
        .collect();

    let mut existing_by_file_name: HashMap<(String, String), SymbolId> = HashMap::new();
    for sym in &graph.symbols {
        if let Some(file) = &sym.file {
            existing_by_file_name
                .entry((file.to_string_lossy().to_string(), sym.name.clone()))
                .or_insert_with(|| sym.id.clone());
        }
    }

    let file_map: HashMap<&str, &FileAnalysis> =
        files.iter().map(|f| (f.path.as_str(), f)).collect();

    let mut c_impl_sites: HashMap<String, Vec<(String, LanguageId, Option<usize>)>> =
        HashMap::new();
    for file in files {
        let Some(lang) = c_impl_language(&file.path) else {
            continue;
        };
        for local in &file.local_symbols {
            if is_bridgeable_symbol_name(&local.name)
                && !matches!(local.kind.as_str(), "declaration" | "prototype" | "import")
            {
                c_impl_sites.entry(local.name.clone()).or_default().push((
                    file.path.clone(),
                    lang,
                    local.line,
                ));
            }
        }
    }

    let swift_files: Vec<&FileAnalysis> = files
        .iter()
        .filter(|f| f.path.ends_with(".swift"))
        .collect();

    // 1. Swift <-> ObjC/C Bridging Headers (`*-Bridging-Header.h` and their `#import`/`#include` headers)
    for header in files
        .iter()
        .filter(|f| crate::analyzer::c_family_syntax::includes::is_bridging_header_path(&f.path))
    {
        let reachable_headers = collect_bridging_headers(header, &file_map);
        let mut declared: Vec<(String, String, Option<usize>)> = Vec::new();
        let mut seen_decl = HashSet::new();

        for hdr in reachable_headers {
            for local in &hdr.local_symbols {
                if is_bridgeable_symbol_name(&local.name)
                    && seen_decl.insert((hdr.path.clone(), local.name.clone()))
                {
                    declared.push((hdr.path.clone(), local.name.clone(), local.line));
                }
            }
            if let Some(source_path) = resolve_source_path(&hdr.path, roots)
                && let Ok(src) = crate::fs_utils::read_source_file(&source_path)
            {
                for (name, line) in extract_header_c_decls(&src) {
                    if is_bridgeable_symbol_name(&name)
                        && seen_decl.insert((hdr.path.clone(), name.clone()))
                    {
                        declared.push((hdr.path.clone(), name, Some(line)));
                    }
                }
            }
        }

        for (hdr_path, sym_name, decl_line) in declared {
            let hdr_lang = language_for_path(&hdr_path).unwrap_or(LanguageId::ObjC);
            let hdr_id = ensure_bridge_node(
                graph,
                &mut node_ids,
                &existing_by_file_name,
                BridgeNodeSpec {
                    file: &hdr_path,
                    sym_name: &sym_name,
                    language: hdr_lang,
                    role: "bridging_decl",
                    line: decl_line,
                },
            );

            // Bridging header -> C / ObjC / C++ implementation
            if let Some(impls) = c_impl_sites.get(&sym_name) {
                for (impl_path, impl_lang, impl_line) in impls {
                    if impl_path == &hdr_path {
                        continue;
                    }
                    let impl_id = ensure_bridge_node(
                        graph,
                        &mut node_ids,
                        &existing_by_file_name,
                        BridgeNodeSpec {
                            file: impl_path,
                            sym_name: &sym_name,
                            language: *impl_lang,
                            role: "c_impl",
                            line: *impl_line,
                        },
                    );
                    push_edge(
                        graph,
                        &mut edge_ids,
                        SymbolEdge {
                            from: hdr_id.clone(),
                            to: impl_id,
                            kind: SymbolEdgeKind::Bridges,
                            provenance: SymbolProvenance::Heuristic,
                            confidence: Confidence::Heuristic,
                        },
                    );
                }
            }

            // Swift consumers referencing symbols exposed by the bridging header
            for swift in &swift_files {
                if !file_references_symbol(swift, &sym_name) {
                    continue;
                }
                let use_line = swift
                    .symbol_usages
                    .iter()
                    .find(|u| u.name == sym_name)
                    .map(|u| u.line);
                let swift_id = ensure_bridge_node(
                    graph,
                    &mut node_ids,
                    &existing_by_file_name,
                    BridgeNodeSpec {
                        file: &swift.path,
                        sym_name: &sym_name,
                        language: LanguageId::Swift,
                        role: "bridging_call",
                        line: use_line,
                    },
                );
                push_edge(
                    graph,
                    &mut edge_ids,
                    SymbolEdge {
                        from: swift_id,
                        to: hdr_id.clone(),
                        kind: SymbolEdgeKind::Bridges,
                        provenance: SymbolProvenance::Heuristic,
                        confidence: Confidence::Heuristic,
                    },
                );
            }
        }
    }

    // 2. Cross-language C-ABI (`extern "C"`, `@_cdecl`, `@_silgen_name`, `export fn` / `extern fn`)
    let mut c_abi_defs: HashMap<String, Vec<(String, LanguageId, usize)>> = HashMap::new();
    let mut c_abi_decls: Vec<(String, LanguageId, String, usize)> = Vec::new();

    for file in files {
        let Some(ext) = Path::new(&file.path).extension().and_then(|e| e.to_str()) else {
            continue;
        };
        if !matches!(
            ext,
            "c" | "cc" | "cpp" | "cxx" | "h" | "hpp" | "m" | "mm" | "rs" | "swift" | "zig"
        ) {
            continue;
        }
        let Ok(src) = resolve_source_path(&file.path, roots)
            .ok_or(())
            .and_then(|p| crate::fs_utils::read_source_file(p).map_err(|_| ()))
        else {
            // Fallback for synthetic FileAnalysis entries without on-disk files (e.g. Zig export_fn/extern_fn)
            if ext == "zig" {
                for local in &file.local_symbols {
                    if local.kind == "export_fn" {
                        c_abi_defs.entry(local.name.clone()).or_default().push((
                            file.path.clone(),
                            LanguageId::C,
                            local.line.unwrap_or(1),
                        ));
                    } else if local.kind == "extern_fn" {
                        c_abi_decls.push((
                            file.path.clone(),
                            LanguageId::C,
                            local.name.clone(),
                            local.line.unwrap_or(1),
                        ));
                    }
                }
            }
            continue;
        };

        let lang = c_abi_language_for_ext(ext);
        match ext {
            "rs" => {
                for (name, line) in extract_rust_c_abi_exports(&src) {
                    c_abi_defs
                        .entry(name)
                        .or_default()
                        .push((file.path.clone(), lang, line));
                }
                for (name, line) in extract_rust_extern_decls(&src) {
                    c_abi_decls.push((file.path.clone(), lang, name, line));
                }
            }
            "swift" => {
                for (name, line, is_def) in extract_swift_c_abi_attrs(&src) {
                    if is_def {
                        c_abi_defs
                            .entry(name)
                            .or_default()
                            .push((file.path.clone(), lang, line));
                    } else {
                        c_abi_decls.push((file.path.clone(), lang, name, line));
                    }
                }
            }
            "zig" => {
                for local in &file.local_symbols {
                    if local.kind == "export_fn" {
                        c_abi_defs.entry(local.name.clone()).or_default().push((
                            file.path.clone(),
                            lang,
                            local.line.unwrap_or(1),
                        ));
                    } else if local.kind == "extern_fn" {
                        c_abi_decls.push((
                            file.path.clone(),
                            lang,
                            local.name.clone(),
                            local.line.unwrap_or(1),
                        ));
                    }
                }
            }
            _ => {
                let externs = extract_c_family_extern_c(&src);
                for (name, line) in externs.defs {
                    c_abi_defs
                        .entry(name)
                        .or_default()
                        .push((file.path.clone(), lang, line));
                }
                for (name, line) in externs.decls {
                    c_abi_decls.push((file.path.clone(), lang, name, line));
                }
            }
        }
    }

    for (decl_path, decl_lang, sym_name, decl_line) in c_abi_decls {
        let Some(defs) = c_abi_defs.get(&sym_name) else {
            continue;
        };
        let decl_id = ensure_bridge_node(
            graph,
            &mut node_ids,
            &existing_by_file_name,
            BridgeNodeSpec {
                file: &decl_path,
                sym_name: &sym_name,
                language: decl_lang,
                role: "c_abi_decl",
                line: Some(decl_line),
            },
        );
        for (def_path, def_lang, def_line) in defs {
            if def_path == &decl_path {
                continue;
            }
            let def_id = ensure_bridge_node(
                graph,
                &mut node_ids,
                &existing_by_file_name,
                BridgeNodeSpec {
                    file: def_path,
                    sym_name: &sym_name,
                    language: *def_lang,
                    role: "c_abi_def",
                    line: Some(*def_line),
                },
            );
            push_edge(
                graph,
                &mut edge_ids,
                SymbolEdge {
                    from: decl_id.clone(),
                    to: def_id,
                    kind: SymbolEdgeKind::Bridges,
                    provenance: SymbolProvenance::Heuristic,
                    confidence: Confidence::Heuristic,
                },
            );
        }
    }
}

struct BridgeNodeSpec<'a> {
    file: &'a str,
    sym_name: &'a str,
    language: LanguageId,
    role: &'a str,
    line: Option<usize>,
}

fn ensure_bridge_node(
    graph: &mut SymbolGraph,
    node_ids: &mut HashSet<String>,
    existing_by_file_name: &HashMap<(String, String), SymbolId>,
    spec: BridgeNodeSpec<'_>,
) -> SymbolId {
    let BridgeNodeSpec {
        file,
        sym_name,
        language,
        role,
        line,
    } = spec;
    if let Some(existing) = existing_by_file_name.get(&(file.to_string(), sym_name.to_string())) {
        return existing.clone();
    }
    let id = SymbolId::new(format!(
        "{file}::bridge::{role}::{}",
        stable_fragment(sym_name)
    ));
    push_node(
        graph,
        node_ids,
        SymbolNode {
            id: id.clone(),
            language,
            kind: SymbolKind::Other(role.to_string()),
            name: sym_name.to_string(),
            qualified_name: None,
            module: None,
            usr: None,
            file: Some(PathBuf::from(file)),
            range: line.map(|l| TextRange {
                start_byte: 0,
                end_byte: 0,
                start_line: l,
                start_col: 1,
                end_line: l,
                end_col: 1,
            }),
            signature: None,
            visibility: Some(SymbolVisibility::Unknown),
            provenance: SymbolProvenance::Heuristic,
        },
    );
    id
}

fn collect_bridging_headers<'a>(
    root_header: &'a FileAnalysis,
    file_map: &HashMap<&str, &'a FileAnalysis>,
) -> Vec<&'a FileAnalysis> {
    let mut out = Vec::new();
    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();
    queue.push_back((root_header, 0usize));

    while let Some((hdr, depth)) = queue.pop_front() {
        if !visited.insert(hdr.path.as_str()) {
            continue;
        }
        out.push(hdr);
        if depth >= 4 {
            continue;
        }
        for imp in &hdr.imports {
            let Some(resolved) = imp.resolved_path.as_deref() else {
                continue;
            };
            if let Some(&next) = file_map.get(resolved) {
                queue.push_back((next, depth + 1));
            }
        }
    }
    out
}

fn file_references_symbol(file: &FileAnalysis, sym_name: &str) -> bool {
    file.symbol_usage_names.contains(sym_name)
        || file.local_uses.iter().any(|u| u == sym_name)
        || file.symbol_usages.iter().any(|u| u.name == sym_name)
}

fn c_impl_language(path: &str) -> Option<LanguageId> {
    match Path::new(path).extension().and_then(|e| e.to_str()) {
        Some("c") => Some(LanguageId::C),
        Some("cc") | Some("cpp") | Some("cxx") => Some(LanguageId::Cpp),
        Some("m") => Some(LanguageId::ObjC),
        Some("mm") => Some(LanguageId::ObjCpp),
        _ => None,
    }
}

fn c_abi_language_for_ext(ext: &str) -> LanguageId {
    match ext {
        "swift" => LanguageId::Swift,
        "m" | "h" => LanguageId::ObjC,
        "mm" => LanguageId::ObjCpp,
        "cc" | "cpp" | "cxx" | "hpp" => LanguageId::Cpp,
        _ => LanguageId::C,
    }
}

fn is_bridgeable_symbol_name(name: &str) -> bool {
    name.len() >= 3
        && !matches!(
            name,
            "int"
                | "void"
                | "char"
                | "bool"
                | "float"
                | "double"
                | "const"
                | "static"
                | "extern"
                | "struct"
                | "enum"
                | "typedef"
                | "return"
                | "sizeof"
                | "NS_ASSUME_NONNULL_BEGIN"
                | "NS_ASSUME_NONNULL_END"
        )
}

static RE_HEADER_FN: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?m)^[ \t]*(?:extern\b[ \t]+)?(?:[A-Za-z_][A-Za-z0-9_* \t]+?)[ \t]+([A-Za-z_][A-Za-z0-9_]{2,})[ \t]*\(")
        .expect("valid header fn regex")
});

static RE_OBJC_IFACE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?m)^[ \t]*@(?:interface|protocol)[ \t]+([A-Za-z_][A-Za-z0-9_]{2,})")
        .expect("valid objc iface regex")
});

fn extract_header_c_decls(source: &str) -> Vec<(String, usize)> {
    let mut out = Vec::new();
    for cap in RE_HEADER_FN.captures_iter(source) {
        if let Some(m) = cap.get(1) {
            out.push((m.as_str().to_string(), line_number(source, m.start())));
        }
    }
    for cap in RE_OBJC_IFACE.captures_iter(source) {
        if let Some(m) = cap.get(1) {
            out.push((m.as_str().to_string(), line_number(source, m.start())));
        }
    }
    out
}

static RE_RUST_C_EXPORT: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r#"(?ms)#\[(?:unsafe\()?no_mangle\)?\][^\n]*\n(?:[ \t]*pub(?:\([^)]*\))?[ \t]+)?(?:unsafe[ \t]+)?extern[ \t]+"C"[ \t]+fn[ \t]+([A-Za-z_][A-Za-z0-9_]*)"#,
    )
    .expect("valid rust c export regex")
});

static RE_RUST_EXTERN_DECL: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r#"(?ms)extern[ \t]+"C"[ \t]*\{([^}]*)\}"#).expect("valid rust extern block regex")
});

static RE_RUST_FN_SIG: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\bfn[ \t]+([A-Za-z_][A-Za-z0-9_]*)").expect("valid rust fn sig"));

fn extract_rust_c_abi_exports(source: &str) -> Vec<(String, usize)> {
    RE_RUST_C_EXPORT
        .captures_iter(source)
        .filter_map(|cap| {
            cap.get(1)
                .map(|m| (m.as_str().to_string(), line_number(source, m.start())))
        })
        .collect()
}

fn extract_rust_extern_decls(source: &str) -> Vec<(String, usize)> {
    let mut out = Vec::new();
    for cap in RE_RUST_EXTERN_DECL.captures_iter(source) {
        if let Some(body) = cap.get(1) {
            for fn_cap in RE_RUST_FN_SIG.captures_iter(body.as_str()) {
                if let Some(m) = fn_cap.get(1) {
                    out.push((
                        m.as_str().to_string(),
                        line_number(source, body.start() + m.start()),
                    ));
                }
            }
        }
    }
    out
}

static RE_SWIFT_C_ATTR: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r#"@_(cdecl|silgen_name)\(\s*"([^"]+)"\s*\)"#).expect("valid swift c attr regex")
});

fn extract_swift_c_abi_attrs(source: &str) -> Vec<(String, usize, bool)> {
    RE_SWIFT_C_ATTR
        .captures_iter(source)
        .filter_map(|cap| {
            let attr = cap.get(1)?.as_str();
            let sym = cap.get(2)?;
            Some((
                sym.as_str().to_string(),
                line_number(source, sym.start()),
                attr == "cdecl",
            ))
        })
        .collect()
}

static RE_EXTERN_C_INLINE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r#"(?m)extern[ \t]+"C"[ \t]+(?:[A-Za-z_][A-Za-z0-9_* \t]+?)[ \t]+([A-Za-z_][A-Za-z0-9_]{2,})[ \t]*\([^;{}]*\)[ \t]*([;{])"#,
    )
    .expect("valid inline extern C regex")
});

static RE_EXTERN_C_BLOCK: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r#"(?ms)extern[ \t]+"C"[ \t]*\{(.*?)\n\}"#).expect("valid extern C block")
});

struct ExternCMatches {
    defs: Vec<(String, usize)>,
    decls: Vec<(String, usize)>,
}

fn extract_c_family_extern_c(source: &str) -> ExternCMatches {
    let mut defs = Vec::new();
    let mut decls = Vec::new();
    for cap in RE_EXTERN_C_INLINE.captures_iter(source) {
        if let (Some(name), Some(term)) = (cap.get(1), cap.get(2)) {
            let line = line_number(source, name.start());
            if term.as_str() == "{" {
                defs.push((name.as_str().to_string(), line));
            } else {
                decls.push((name.as_str().to_string(), line));
            }
        }
    }
    for cap in RE_EXTERN_C_BLOCK.captures_iter(source) {
        if let Some(body) = cap.get(1) {
            for fn_cap in RE_HEADER_FN.captures_iter(body.as_str()) {
                if let Some(m) = fn_cap.get(1) {
                    let abs_start = body.start() + m.start();
                    let line = line_number(source, abs_start);
                    let tail = &source[abs_start..source.len().min(abs_start + 200)];
                    let semi = tail.find(';').unwrap_or(usize::MAX);
                    let brace = tail.find('{').unwrap_or(usize::MAX);
                    if brace < semi {
                        defs.push((m.as_str().to_string(), line));
                    } else {
                        decls.push((m.as_str().to_string(), line));
                    }
                }
            }
        }
    }
    ExternCMatches { defs, decls }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swift_notification_center_edges_share_literal_target() {
        let source = r#"
import Foundation

final class DocumentEvents {
    func publishChange() {
        NotificationCenter.default.post(name: .vcDocumentChanged, object: self)
    }

    func observeChange() {
        NotificationCenter.default.addObserver(forName: .vcDocumentChanged, object: nil, queue: .main) { _ in }
    }
}
"#;
        let mut graph = SymbolGraph::new();
        enrich_source(
            &mut graph,
            "Sources/App/DocumentEvents.swift",
            LanguageId::Swift,
            source,
        );

        let emit = edge_to(
            &graph,
            SymbolEdgeKind::NotificationEmit,
            ".vcDocumentChanged",
        );
        let observe = edge_to(
            &graph,
            SymbolEdgeKind::NotificationObserve,
            ".vcDocumentChanged",
        );
        assert!(emit.is_some(), "missing emit edge: {:#?}", graph.edges);
        assert!(
            observe.is_some(),
            "missing observe edge: {:#?}",
            graph.edges
        );
        assert_eq!(emit.unwrap().to, observe.unwrap().to);
    }

    #[test]
    fn objc_notification_and_selector_edges_are_static() {
        let source = r#"
static NSString * const VCDocumentChangedNotification = @"vcDocumentChanged";

- (void)wireUp:(UIButton *)button {
    [[NSNotificationCenter defaultCenter] addObserver:self selector:@selector(handleDocumentChanged:) name:VCDocumentChangedNotification object:nil];
    [button addTarget:self action:@selector(handleTap:) forControlEvents:UIControlEventTouchUpInside];
}

- (void)publish {
    [[NSNotificationCenter defaultCenter] postNotificationName:VCDocumentChangedNotification object:self];
}
"#;
        let mut graph = SymbolGraph::new();
        enrich_source(
            &mut graph,
            "objc/EditorViewController.m",
            LanguageId::ObjC,
            source,
        );

        assert!(
            edge_to(
                &graph,
                SymbolEdgeKind::NotificationEmit,
                "vcDocumentChanged"
            )
            .is_some(),
            "missing ObjC notification emit: {:#?}",
            graph.edges
        );
        assert!(
            edge_to(
                &graph,
                SymbolEdgeKind::NotificationObserve,
                "vcDocumentChanged"
            )
            .is_some(),
            "missing ObjC notification observe: {:#?}",
            graph.edges
        );
        assert!(
            edge_to(
                &graph,
                SymbolEdgeKind::SelectorMessage,
                "handleDocumentChanged:"
            )
            .is_some(),
            "missing NSNotificationCenter selector: {:#?}",
            graph.edges
        );
        assert!(
            edge_to(&graph, SymbolEdgeKind::SelectorMessage, "handleTap:").is_some(),
            "missing target-action selector: {:#?}",
            graph.edges
        );
        assert!(graph.edges.iter().all(|edge| {
            edge.confidence == Confidence::Heuristic
                && edge.provenance == SymbolProvenance::Heuristic
        }));
    }

    #[test]
    fn qualified_notification_constants_are_not_truncated() {
        let source = r#"
import AppKit

final class ViewObserver {
    func observe() {
        NotificationCenter.default.addObserver(forName: NSView.boundsDidChangeNotification, object: nil, queue: .main) { _ in }
    }
}
"#;
        let mut graph = SymbolGraph::new();
        enrich_source(
            &mut graph,
            "Sources/App/ViewObserver.swift",
            LanguageId::Swift,
            source,
        );

        assert!(
            edge_to(
                &graph,
                SymbolEdgeKind::NotificationObserve,
                "NSView.boundsDidChangeNotification"
            )
            .is_some(),
            "missing qualified notification observe: {:#?}",
            graph.edges
        );
    }

    fn edge_to(graph: &SymbolGraph, kind: SymbolEdgeKind, target_name: &str) -> Option<SymbolEdge> {
        let target = graph
            .symbols
            .iter()
            .find(|node| node.name == target_name)
            .map(|node| node.id.clone())?;
        graph
            .edges
            .iter()
            .find(|edge| edge.kind == kind && edge.to == target)
            .cloned()
    }
}
