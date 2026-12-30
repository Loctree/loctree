// Rust analyzer module structure
mod channels;
pub mod expand;
mod imports;
mod includes;
mod naming;
mod preprocess;
mod tauri;
mod usages;

// Re-export public items
pub use imports::CrateModuleMap;
pub(crate) use usages::{QualifiedCalls, qualified_calls};

// Imports from submodules
pub(crate) use imports::{
    expand_use_brace_paths, parse_rust_brace_names, split_use_prefix_and_braces,
};
use naming::exposed_command_name;
use preprocess::{
    cfg_test_external_mod_decls, file_super_scope, find_balanced_bracket, inline_mod_depth_at,
    retreat_inline_supers, strip_cfg_attributes, strip_function_body_uses,
};
pub(crate) use preprocess::{
    cfg_test_external_mod_decls as cfg_test_external_mod_declarations, skip_char_literal,
    strip_cfg_test_modules, strip_comments, strip_quote_macro_bodies, strip_string_spans,
};
use tauri::{extract_plugin_identifier, extract_plugin_name};
use usages::{
    collect_identifier_mentions, collect_rust_signature_uses, extract_bare_function_calls,
    extract_function_arguments, extract_identifier_usages, extract_path_qualified_calls,
    extract_struct_field_type_paths, extract_struct_field_types,
    extract_type_alias_qualified_paths,
};

// External imports
use super::regexes::{
    regex_custom_command_fn, regex_event_const_rust, regex_event_emit_rust,
    regex_event_listen_rust, regex_rust_async_main_attr, regex_rust_fn_main, regex_rust_mod_decl,
    regex_rust_pub_use, regex_rust_use, regex_tauri_command_fn, regex_tauri_generate_handler,
    rust_pub_const_regexes, rust_pub_decl_regexes,
};
use super::{index_lines, offset_to_line};
use crate::semantic::rust::parse_impl_blocks;
use crate::types::{
    CommandRef, EventRef, ExportSymbol, FileAnalysis, ImplMethod, ImportEntry, ImportKind,
    LocalSymbol, LogLevel, LogMessage, ParamInfo, ReexportEntry, ReexportKind, SymbolUsage,
};
use regex::Regex;
use std::collections::HashSet;
use std::sync::OnceLock;

/// Extract params from content starting at a given position after function name.
/// Looks for `(...)` and parses the params inside.
fn extract_rust_fn_params(content: &str, after_name_pos: usize) -> Vec<ParamInfo> {
    // Find opening paren
    let rest = &content[after_name_pos..];
    let Some(paren_start) = rest.find('(') else {
        return Vec::new();
    };

    // Find matching closing paren (handle nested generics)
    let params_start = after_name_pos + paren_start + 1;
    let mut depth = 1;
    let mut end_pos = params_start;
    for (i, ch) in content[params_start..].char_indices() {
        match ch {
            '(' | '<' | '[' | '{' => depth += 1,
            ')' | '>' | ']' | '}' => {
                depth -= 1;
                if depth == 0 {
                    end_pos = params_start + i;
                    break;
                }
            }
            _ => {}
        }
    }

    if depth != 0 {
        return Vec::new();
    }

    let params_text = &content[params_start..end_pos];
    parse_rust_params(params_text)
}

/// Parse Rust function params like `x: i32, y: &str, z: Option<T>`.
/// Skips `self`, `&self`, `&mut self`.
fn parse_rust_params(params_text: &str) -> Vec<ParamInfo> {
    let mut params = Vec::new();
    let mut current = String::new();
    let mut depth: usize = 0;

    for ch in params_text.chars() {
        match ch {
            '<' | '(' | '[' | '{' => {
                depth += 1;
                current.push(ch);
            }
            '>' | ')' | ']' | '}' => {
                depth = depth.saturating_sub(1);
                current.push(ch);
            }
            ',' if depth == 0 => {
                if let Some(p) = parse_single_rust_param(current.trim()) {
                    params.push(p);
                }
                current.clear();
            }
            _ => current.push(ch),
        }
    }

    // Last param
    if !current.trim().is_empty()
        && let Some(p) = parse_single_rust_param(current.trim())
    {
        params.push(p);
    }

    params
}

/// Parse a single Rust param like `name: Type`.
fn parse_single_rust_param(param: &str) -> Option<ParamInfo> {
    let param = param.trim();
    if param.is_empty() {
        return None;
    }

    // Skip self variants
    if param == "self"
        || param == "&self"
        || param == "&mut self"
        || param == "mut self"
        || param.starts_with("self:")
    {
        return None;
    }

    // Parse `name: Type` or `mut name: Type`
    let param = param.strip_prefix("mut ").unwrap_or(param);

    if let Some((name, type_ann)) = param.split_once(':') {
        Some(ParamInfo {
            name: name.trim().to_string(),
            type_annotation: Some(type_ann.trim().to_string()),
            has_default: false, // Rust doesn't have default params
        })
    } else {
        // Just a name without type annotation (rare in Rust)
        Some(ParamInfo {
            name: param.to_string(),
            type_annotation: None,
            has_default: false,
        })
    }
}

fn rust_local_decl_regexes() -> &'static Vec<(&'static str, Regex)> {
    static RE: OnceLock<Vec<(&'static str, Regex)>> = OnceLock::new();
    RE.get_or_init(|| {
        vec![
            (
                "function",
                Regex::new(
                    r#"(?m)^\s*(?:pub\s*(?:\([^)]*\)\s*)?)?(?:async\s+|const\s+|unsafe\s+|extern(?:\s+"[^"]+")?\s+)*fn\s+([A-Za-z_][A-Za-z0-9_]*)"#,
                )
                .expect("valid rust fn regex"),
            ),
            (
                "struct",
                Regex::new(
                    r#"(?m)^\s*(?:pub\s*(?:\([^)]*\)\s*)?)?struct\s+([A-Za-z_][A-Za-z0-9_]*)"#,
                )
                .expect("valid rust struct regex"),
            ),
            (
                "enum",
                Regex::new(
                    r#"(?m)^\s*(?:pub\s*(?:\([^)]*\)\s*)?)?enum\s+([A-Za-z_][A-Za-z0-9_]*)"#,
                )
                .expect("valid rust enum regex"),
            ),
            (
                "trait",
                Regex::new(
                    r#"(?m)^\s*(?:pub\s*(?:\([^)]*\)\s*)?)?trait\s+([A-Za-z_][A-Za-z0-9_]*)"#,
                )
                .expect("valid rust trait regex"),
            ),
            (
                "type",
                Regex::new(
                    r#"(?m)^\s*(?:pub\s*(?:\([^)]*\)\s*)?)?type\s+([A-Za-z_][A-Za-z0-9_]*)"#,
                )
                .expect("valid rust type regex"),
            ),
            (
                "union",
                Regex::new(
                    r#"(?m)^\s*(?:pub\s*(?:\([^)]*\)\s*)?)?union\s+([A-Za-z_][A-Za-z0-9_]*)"#,
                )
                .expect("valid rust union regex"),
            ),
            (
                "const",
                Regex::new(
                    r#"(?m)^\s*(?:pub\s*(?:\([^)]*\)\s*)?)?const\s+([A-Za-z_][A-Za-z0-9_]*)"#,
                )
                .expect("valid rust const regex"),
            ),
            (
                "static",
                Regex::new(
                    r#"(?m)^\s*(?:pub\s*(?:\([^)]*\)\s*)?)?static\s+(?:mut\s+)?(?:ref\s+)?([A-Za-z_][A-Za-z0-9_]*)"#,
                )
                .expect("valid rust static regex"),
            ),
        ]
    })
}

fn rust_line_context(lines: &[&str], line: usize) -> String {
    if line == 0 {
        return String::new();
    }
    lines
        .get(line.saturating_sub(1))
        .map(|l| l.trim().to_string())
        .unwrap_or_default()
}

fn rust_fn_context_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"(?m)^\s*(?:pub\s*(?:\([^)]*\)\s*)?)?(?:async\s+|const\s+|unsafe\s+|extern(?:\s+"[^"]+")?\s+)*fn\s+([A-Za-z_][A-Za-z0-9_]*)"#,
        )
        .expect("valid rust function context regex")
    })
}

fn rust_log_macro_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"(?m)(?P<macro>(?:(?:tracing|log)::)?(?:trace|debug|info|warn|error)!|(?:println|eprintln|print|eprint|panic|unimplemented|todo|unreachable)!)\s*\("#,
        )
        .expect("valid rust log macro regex")
    })
}

fn nearest_function_context(functions: &[(usize, String)], line: usize) -> Option<String> {
    functions
        .iter()
        .take_while(|(fn_line, _)| *fn_line <= line)
        .last()
        .map(|(_, name)| name.clone())
}

fn extract_rust_format_string(input: &str) -> Option<String> {
    let mut literals = Vec::new();
    let mut escaped = false;
    let mut in_string = false;
    let mut start = 0usize;
    for (idx, ch) in input.char_indices() {
        if !in_string {
            if ch == '"' {
                in_string = true;
                start = idx + ch.len_utf8();
            }
            continue;
        }
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == '"' {
            literals.push(input[start..idx].to_string());
            if literals.len() >= 2 {
                break;
            }
            in_string = false;
        }
    }
    if input.trim_start().starts_with("target:") && literals.len() > 1 {
        literals.get(1).cloned()
    } else {
        literals.into_iter().next()
    }
}

fn rust_log_level(macro_name: &str) -> LogLevel {
    let base = macro_name
        .trim_end_matches('!')
        .rsplit("::")
        .next()
        .unwrap_or(macro_name);
    match base {
        "trace" => LogLevel::Trace,
        "debug" => LogLevel::Debug,
        "warn" => LogLevel::Warn,
        "error" | "eprintln" | "eprint" => LogLevel::Error,
        "panic" | "unimplemented" | "todo" | "unreachable" => LogLevel::Panic,
        _ => LogLevel::Info,
    }
}

fn collect_impl_methods(content: &str) -> Vec<ImplMethod> {
    let mut out = Vec::new();
    for block in parse_impl_blocks(content) {
        for method in block.methods {
            out.push(ImplMethod {
                name: method.name,
                qualifier: block.type_name.clone(),
                trait_qualifier: block.trait_name.clone(),
                line: Some(offset_to_line(content, method.byte_offset)),
                is_async: method.is_async,
                visibility: method.visibility,
                is_definition: true,
            });
        }
    }
    out
}

fn collect_rust_log_messages(content: &str) -> Vec<LogMessage> {
    let _lines = index_lines(content);
    let functions: Vec<(usize, String)> = rust_fn_context_regex()
        .captures_iter(content)
        .filter_map(|caps| {
            let name = caps.get(1)?;
            Some((
                offset_to_line(content, name.start()),
                name.as_str().to_string(),
            ))
        })
        .collect();
    let mut messages = Vec::new();
    for caps in rust_log_macro_regex().captures_iter(content) {
        let Some(macro_match) = caps.name("macro") else {
            continue;
        };
        let Some(full_match) = caps.get(0) else {
            continue;
        };
        let line = offset_to_line(content, macro_match.start());
        let args_start = full_match.end();
        let args_tail = &content[args_start..];
        let format_string = extract_rust_format_string(args_tail).unwrap_or_default();
        if format_string.is_empty() {
            continue;
        }
        messages.push(LogMessage {
            level: rust_log_level(macro_match.as_str()),
            macro_or_fn: macro_match.as_str().to_string(),
            format_string,
            line,
            function_context: nearest_function_context(&functions, line),
        });
    }
    messages
}

fn collect_rust_local_symbols(
    content: &str,
    lines: &[&str],
    exported_names: &HashSet<String>,
) -> Vec<LocalSymbol> {
    let _indexed = index_lines(content);
    let mut locals = Vec::new();
    const SKIP_NAMES: &[&str] = &["fn"];

    for (kind, re) in rust_local_decl_regexes() {
        for caps in re.captures_iter(content) {
            let Some(name) = caps.get(1) else { continue };
            let name_str = name.as_str().to_string();
            if exported_names.contains(&name_str) {
                continue;
            }
            if SKIP_NAMES.contains(&name_str.as_str()) {
                continue;
            }
            let line = offset_to_line(content, name.start());
            locals.push(LocalSymbol {
                name: name_str,
                kind: (*kind).to_string(),
                line: Some(line),
                context: rust_line_context(lines, line),
                is_exported: false,
            });
        }
    }

    locals
}

fn collect_rust_enum_variants(content: &str) -> Vec<LocalSymbol> {
    static ENUM_HEAD: OnceLock<Regex> = OnceLock::new();
    let enum_head = ENUM_HEAD.get_or_init(|| {
        Regex::new(r#"(?m)^\s*(?:pub\s*(?:\([^)]*\)\s*)?)?enum\s+([A-Za-z_][A-Za-z0-9_]*)[^;{]*\{"#)
            .expect("valid rust enum head regex")
    });
    let bytes = content.as_bytes();
    let mut variants = Vec::new();

    for captures in enum_head.captures_iter(content) {
        let Some(owner) = captures.get(1) else {
            continue;
        };
        let Some(head) = captures.get(0) else {
            continue;
        };
        let body_start = head.end();
        let mut brace_depth = 1i32;
        let mut body_end = content.len();
        for (offset, byte) in bytes.iter().enumerate().skip(body_start) {
            match byte {
                b'{' => brace_depth += 1,
                b'}' => {
                    brace_depth -= 1;
                    if brace_depth == 0 {
                        body_end = offset;
                        break;
                    }
                }
                _ => {}
            }
        }

        let body = &content[body_start..body_end];
        let mut segment_start = 0usize;
        let mut paren_depth = 0i32;
        let mut bracket_depth = 0i32;
        let mut nested_brace_depth = 0i32;
        for (offset, byte) in body
            .bytes()
            .enumerate()
            .chain(std::iter::once((body.len(), b',')))
        {
            match byte {
                b'(' => paren_depth += 1,
                b')' => paren_depth = paren_depth.saturating_sub(1),
                b'[' => bracket_depth += 1,
                b']' => bracket_depth = bracket_depth.saturating_sub(1),
                b'{' => nested_brace_depth += 1,
                b'}' => nested_brace_depth = nested_brace_depth.saturating_sub(1),
                b',' if paren_depth == 0 && bracket_depth == 0 && nested_brace_depth == 0 => {
                    if let Some((name, relative_offset)) =
                        rust_enum_variant_name(&body[segment_start..offset])
                    {
                        let absolute_offset = body_start + segment_start + relative_offset;
                        let line = offset_to_line(content, absolute_offset);
                        variants.push(LocalSymbol {
                            name: name.to_string(),
                            kind: "enum_variant".to_string(),
                            line: Some(line),
                            // Keep the qualified `enum variant Owner::Name`
                            // shape: aicx::memory_link strips this exact
                            // prefix to build symbol paths, and the
                            // where-symbol CLI contract (e2e) prints it. The
                            // raw source line carries neither the owner nor
                            // the symbol kind.
                            context: format!("enum variant {}::{}", owner.as_str(), name),
                            is_exported: false,
                        });
                    }
                    segment_start = offset.saturating_add(1);
                }
                _ => {}
            }
        }
    }

    variants
}

fn rust_enum_variant_name(segment: &str) -> Option<(&str, usize)> {
    let mut offset = 0usize;
    loop {
        offset += segment[offset..]
            .find(|ch: char| !ch.is_whitespace())
            .unwrap_or(segment.len().saturating_sub(offset));
        let rest = segment.get(offset..)?;
        if rest.is_empty() {
            return None;
        }
        if let Some(attribute) = rest.strip_prefix("#[") {
            let close = find_balanced_bracket(attribute);
            if close == 0 && !attribute.starts_with(']') {
                return None;
            }
            offset += 2 + close + 1;
            continue;
        }
        break;
    }

    let rest = segment.get(offset..)?;
    let ident_len = rest
        .char_indices()
        .take_while(|(index, ch)| {
            if *index == 0 {
                ch.is_ascii_alphabetic() || *ch == '_'
            } else {
                ch.is_ascii_alphanumeric() || *ch == '_'
            }
        })
        .map(|(index, ch)| index + ch.len_utf8())
        .last()?;
    Some((&rest[..ident_len], offset))
}

fn collect_symbol_usages_from_lines(
    lines: &[&str],
    names: &HashSet<String>,
    max: usize,
) -> Vec<SymbolUsage> {
    let mut usages = Vec::new();
    let mut seen: HashSet<(String, usize)> = HashSet::new();

    for (idx, line) in lines.iter().enumerate() {
        if usages.len() >= max {
            break;
        }
        let mut start: Option<usize> = None;
        for (i, ch) in line.char_indices() {
            let is_ident = ch.is_ascii_alphanumeric() || ch == '_';
            if is_ident {
                if start.is_none() {
                    start = Some(i);
                }
                continue;
            }
            if let Some(begin) = start.take() {
                let token = &line[begin..i];
                let Some(first) = token.chars().next() else {
                    continue;
                };
                if !(first.is_ascii_alphabetic() || first == '_') {
                    continue;
                }
                if !names.contains(token) {
                    continue;
                }
                let line_num = idx + 1;
                if seen.insert((token.to_string(), line_num)) {
                    usages.push(SymbolUsage {
                        name: token.to_string(),
                        line: line_num,
                        context: line.trim().to_string(),
                    });
                    if usages.len() >= max {
                        break;
                    }
                }
            }
        }
        if usages.len() >= max {
            break;
        }
        if let Some(begin) = start.take() {
            let token = &line[begin..];
            let Some(first) = token.chars().next() else {
                continue;
            };
            if !(first.is_ascii_alphabetic() || first == '_') {
                continue;
            }
            if !names.contains(token) {
                continue;
            }
            let line_num = idx + 1;
            if seen.insert((token.to_string(), line_num)) {
                usages.push(SymbolUsage {
                    name: token.to_string(),
                    line: line_num,
                    context: line.trim().to_string(),
                });
            }
        }
    }

    usages
}

fn declaration_start(declaration: regex::Match<'_>) -> usize {
    // The Rust use patterns accept whitespace across lines. Comments have
    // been replaced by spaces, so the first token locates the declaration.
    let text = declaration.as_str();
    declaration.end() - text.trim_start().len()
}

pub(crate) fn analyze_rust_file(
    content: &str,
    relative: String,
    custom_command_macros: &[String],
) -> FileAnalysis {
    let uncommented = strip_comments(content);
    let content = uncommented.as_str();
    let _source_lines = index_lines(content);
    let mut analysis = FileAnalysis::new(relative.clone());
    let mut event_emits = Vec::new();
    let mut event_listens = Vec::new();

    // Extract plugin identifier for Tauri plugins
    // Tries: 1) #![plugin(identifier = "...")] attribute
    //        2) tauri-plugin-XXX in path
    //        3) plugins/XXX/ in path
    let plugin_identifier = extract_plugin_identifier(content, &relative);

    // Strip #[cfg(test)] modules and inline function-body imports to avoid false positive cycles
    let event_scan_content = strip_cfg_test_modules(content);
    let production_content = strip_function_body_uses(&event_scan_content);
    let _production_lines = index_lines(&production_content);
    let super_scope = file_super_scope(content);

    for caps in regex_rust_use().captures_iter(&production_content) {
        let matched = caps.get(1).map(|m| m.as_str()).unwrap_or("").trim();
        if matched.is_empty() {
            continue;
        }
        // Inside N inline `mod` blocks the first N `super` segments stay in
        // this file. A path that climbs only to the file itself is not an edge.
        let at = declaration_start(caps.get(0).expect("matched Rust use declaration"));
        let Some(source_owned) = retreat_inline_supers(
            matched,
            inline_mod_depth_at(&production_content, at),
            &super_scope,
        ) else {
            continue;
        };
        let source = source_owned.as_str();

        let mut imp = ImportEntry::new(source.to_string(), ImportKind::Static);
        imp.line = Some(offset_to_line(&production_content, at));

        // Track crate-internal import patterns for dead code detection
        imp.raw_path = source.to_string();
        imp.is_crate_relative = source.starts_with("crate::");
        imp.is_super_relative = source.starts_with("super::");
        imp.is_self_relative = source.starts_with("self::");

        // Parse symbols from use statements like `use foo::{Bar, Baz}`
        if source.contains('{') && source.contains('}') {
            // match the FIRST `{` against its balanced closing `}`,
            // not the LAST `}` in the string — `std::{fs, process::{Command,
            // Stdio}}` has two closing braces, and the previous
            // splitn(2,'{') + trim_end_matches('}') ate both, corrupting the
            // nested group into `{Command` / `Stdio}` symbol fragments.
            if let Some((prefix, braces)) = split_use_prefix_and_braces(source) {
                let names = parse_rust_brace_names(braces);
                for (original, exported) in names {
                    imp.symbols.push(crate::types::ImportSymbol {
                        name: original.clone(),
                        alias: if original != exported {
                            Some(exported)
                        } else {
                            None
                        },
                        is_default: false,
                    });
                }
                // Set source to the prefix for better matching
                imp.source = prefix.to_string();
            }
        } else {
            // Single import like `use foo::Bar`, `use foo::*`, or
            // `use foo::Bar as Baz`. split off the `as` alias BEFORE
            // segment-splitting and BEFORE it becomes `imp.source` — the
            // resolver takes `imp.source` verbatim (see
            // `resolve_rust_import`), and a raw `home_unix as platform` is
            // not a resolvable module path, silently dropping the edge.
            let (path_part, alias) = match source.split_once(" as ") {
                Some((path, alias)) => (path.trim(), Some(alias.trim().to_string())),
                None => (source, None),
            };
            if alias.is_some() {
                imp.source = path_part.to_string();
            }
            if let Some(last_segment) = path_part.rsplit("::").next() {
                let last = last_segment.trim();
                if last == "*" {
                    // Star import - add "*" as symbol to trigger star_used check
                    imp.symbols.push(crate::types::ImportSymbol {
                        name: "*".to_string(),
                        alias: None,
                        is_default: false,
                    });
                    // Also set source to the prefix path
                    if let Some(prefix) = path_part.rsplit_once("::") {
                        imp.source = prefix.0.to_string();
                    }
                } else if !last.is_empty() && last != "self" {
                    imp.symbols.push(crate::types::ImportSymbol {
                        name: last.to_string(),
                        alias,
                        is_default: false,
                    });
                }
            }
        }

        analysis.imports.push(imp);
    }

    for caps in regex_rust_pub_use().captures_iter(content) {
        let matched = caps.get(1).map(|m| m.as_str()).unwrap_or("").trim();
        if matched.is_empty() {
            continue;
        }
        let at = declaration_start(caps.get(0).expect("matched Rust reexport declaration"));
        let Some(raw_owned) =
            retreat_inline_supers(matched, inline_mod_depth_at(content, at), &super_scope)
        else {
            continue;
        };
        let raw = raw_owned.as_str();
        let line = Some(offset_to_line(content, at));

        if raw.contains('{') && raw.contains('}') {
            if let Some((prefix, braces)) = split_use_prefix_and_braces(raw) {
                for (item_source, original, exported) in expand_use_brace_paths(prefix, braces) {
                    analysis.reexports.push(ReexportEntry {
                        source: item_source,
                        kind: ReexportKind::Named(vec![(original, exported.clone())]),
                        resolved: None,
                    });
                    analysis
                        .exports
                        .push(ExportSymbol::new(exported, "reexport", "named", line));
                }
            }
        } else if raw.ends_with("::*") {
            analysis.reexports.push(ReexportEntry {
                source: raw.to_string(),
                kind: ReexportKind::Star,
                resolved: None,
            });
        } else {
            // pub use foo::bar as Baz;
            let (path_part, original_name, export_name) =
                if let Some((path, alias)) = raw.split_once(" as ") {
                    // Extract original name from path (last segment)
                    let orig = path.trim().rsplit("::").next().unwrap_or(path.trim());
                    (path.trim(), orig, alias.trim())
                } else {
                    let mut segments = raw.rsplitn(2, "::");
                    let name = segments.next().unwrap_or(raw).trim();
                    let _ = segments.next();
                    (raw, name, name) // No alias - same name
                };

            analysis.reexports.push(ReexportEntry {
                source: path_part.to_string(),
                kind: ReexportKind::Named(vec![(
                    original_name.to_string(),
                    export_name.to_string(),
                )]),
                resolved: None,
            });
            analysis.exports.push(ExportSymbol::new(
                export_name.to_string(),
                "reexport",
                "named",
                line,
            ));
        }
    }

    // Scan function-local imports as well as file-level imports. Keep test modules
    // so crate-qualified imports still produce edges. Resolve `super` relative to
    // the containing module and deduplicate imports found by the first pass.
    for caps in regex_rust_use().captures_iter(content) {
        let original = caps
            .get(1)
            .map(|m| m.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if original.is_empty() {
            continue;
        }
        let at = declaration_start(caps.get(0).expect("matched Rust use declaration"));
        let depth = inline_mod_depth_at(content, at);
        let Some(adjusted) = retreat_inline_supers(&original, depth, &super_scope) else {
            continue;
        };
        if adjusted == "super::*" && depth == 0 {
            continue;
        }
        if analysis.imports.iter().any(|entry| {
            entry.source == adjusted
                || entry.raw_path == adjusted
                || entry.source == original
                || entry.raw_path == original
        }) {
            continue;
        }
        let mut imp = ImportEntry::new(adjusted.clone(), ImportKind::Static);
        imp.line = Some(offset_to_line(content, at));
        imp.raw_path = adjusted.clone();
        imp.is_crate_relative = adjusted.starts_with("crate::");
        imp.is_super_relative = adjusted.starts_with("super::") || adjusted == "super";
        imp.is_self_relative = adjusted.starts_with("self::");
        if let Some(prefix) = adjusted.strip_suffix("::*")
            && !prefix.is_empty()
            && prefix.split("::").all(|segment| segment == "super")
        {
            imp.source = prefix.to_string();
            imp.symbols.push(crate::types::ImportSymbol {
                name: "*".to_string(),
                alias: None,
                is_default: false,
            });
        }
        analysis.imports.push(imp);
    }

    // Qualified trait or type paths in `impl <Trait> for <Type>` headers
    // (e.g. `impl exampleapp_core::ai_formatting::FormattingAgent for MaxConsultation`)
    // reference modules without a separate `use` statement.
    let impl_blocks = if production_content.contains("impl") && production_content.contains("::") {
        let impl_scan_content = strip_string_spans(&production_content);
        parse_impl_blocks(&impl_scan_content)
    } else {
        Vec::new()
    };
    for block in impl_blocks {
        for (path_str, offset) in block
            .trait_name
            .as_deref()
            .zip(block.trait_offset)
            .into_iter()
            .chain(std::iter::once((
                block.type_name.as_str(),
                block.type_offset,
            )))
        {
            if !path_str.contains("::")
                || path_str.starts_with("std::")
                || path_str.starts_with("core::")
                || path_str.starts_with("alloc::")
            {
                continue;
            }
            let head = path_str.split("::").next().unwrap_or(path_str);
            let is_stdlib_alias = analysis.imports.iter().any(|imp| {
                (imp.source.starts_with("std")
                    || imp.source.starts_with("core")
                    || imp.source.starts_with("alloc")
                    || imp.raw_path.starts_with("std::")
                    || imp.raw_path.starts_with("core::")
                    || imp.raw_path.starts_with("alloc::"))
                    && imp
                        .symbols
                        .iter()
                        .any(|s| s.name == head || s.alias.as_deref() == Some(head))
            });
            if is_stdlib_alias {
                continue;
            }
            if analysis
                .imports
                .iter()
                .any(|e| e.source == path_str || e.raw_path == path_str)
            {
                continue;
            }
            let mut imp = ImportEntry::new(path_str.to_string(), ImportKind::Static);
            imp.line = Some(offset_to_line(&production_content, offset));
            imp.raw_path = path_str.to_string();
            imp.is_crate_relative = path_str.starts_with("crate::");
            imp.is_super_relative = path_str.starts_with("super::");
            imp.is_self_relative = path_str.starts_with("self::");
            if let Some(last) = path_str.rsplit("::").next()
                && !last.is_empty()
                && last != "self"
            {
                imp.symbols.push(crate::types::ImportSymbol {
                    name: last.to_string(),
                    alias: None,
                    is_default: false,
                });
            }
            analysis.imports.push(imp);
        }
    }

    // Parse `mod foo;` declarations as imports
    // This creates a dependency edge from the declaring file to the module file
    for caps in regex_rust_mod_decl().captures_iter(&production_content) {
        if let Some(mod_name) = caps.get(2) {
            // Anchor the declaration on its own line: `where-symbol` answers
            // module names with this site (a `mod x;` IS where `x` is defined
            // in Rust's namespace), and a site without a line is not an answer.
            let decl_line = offset_to_line(&production_content, mod_name.start());
            let mod_name = mod_name.as_str();

            // Check for #[path = "..."] attribute (group 1)
            let custom_path = caps.get(1).map(|m| m.as_str().to_string());

            // Create import source in format: mod::name or mod::path::name for #[path]
            let source = if let Some(path) = &custom_path {
                // #[path = "foo.rs"] mod bar; -> mod::path:foo.rs
                format!("mod::path:{}", path)
            } else {
                // Regular mod foo; -> mod::foo
                format!("mod::{}", mod_name)
            };

            let mut imp = ImportEntry::new(source.clone(), ImportKind::Static);
            imp.raw_path = source;
            imp.line = Some(decl_line);
            imp.is_crate_relative = false;
            imp.is_super_relative = false;
            imp.is_self_relative = false;
            // Mark as mod declaration - this is NOT an import edge for cycle detection
            imp.is_mod_declaration = true;

            // Add the module name as an imported symbol
            imp.symbols.push(crate::types::ImportSymbol {
                name: mod_name.to_string(),
                alias: None,
                is_default: false,
            });

            analysis.imports.push(imp);
        }
    }

    // `strip_cfg_test_modules` removes an external `#[cfg(test)] mod name;`
    // so its `#[path]` cannot bind to the next declaration. The declaration
    // is still a file the parent names, so it keeps a `mod` edge. The
    // cfg-test marker stays, and a later pass can mark that file test-only.
    for decl in cfg_test_external_mod_decls(content) {
        let line = Some(offset_to_line(content, decl.name_offset));
        let source = if let Some(path) = &decl.path {
            format!("mod::path:{path}")
        } else {
            format!("mod::{}", decl.name)
        };
        let mut imp = ImportEntry::new(source.clone(), ImportKind::Static);
        imp.raw_path = source;
        imp.line = line;
        imp.is_mod_declaration = true;
        imp.symbols.push(crate::types::ImportSymbol {
            name: decl.name.clone(),
            alias: None,
            is_default: false,
        });
        analysis.imports.push(imp);

        let source = format!("cfg-test-mod::{}", decl.name);
        let mut imp = ImportEntry::new(source.clone(), ImportKind::Static);
        imp.line = line;
        imp.raw_path = source;
        analysis.imports.push(imp);
    }

    // Extract include_str!, include_bytes!, include!, and build.rs reads
    let includes = includes::extract_rust_includes(content, &relative);
    for inc in includes {
        if inc.is_dynamic {
            let mut imp = ImportEntry::new(inc.raw.clone(), ImportKind::Dynamic);
            imp.line = Some(inc.line);
            imp.resolution = crate::types::ImportResolutionKind::Dynamic;
            imp.raw_path = format!("{}!({})", inc.macro_name, inc.raw);
            if !analysis.dynamic_imports.contains(&inc.raw) {
                analysis.dynamic_imports.push(inc.raw.clone());
            }
            analysis.imports.push(imp);
        } else {
            let mut imp = ImportEntry::new(inc.raw.clone(), ImportKind::Static);
            imp.line = Some(inc.line);
            imp.resolution = crate::types::ImportResolutionKind::Unknown;
            imp.raw_path = format!("{}!(\"{}\")", inc.macro_name, inc.raw);
            analysis.imports.push(imp);
        }
    }

    // a fixture/test string body (e.g. an r#"..."# literal holding a
    // sample source file) can contain text that LOOKS like a real
    // declaration (`pub fn hello() {}`). Scanning raw `content` registers it
    // as a real export/local symbol and, downstream, a bogus
    // enclosing_symbol. `strip_string_spans` blanks string/raw-string
    // literal BODIES only, preserving line numbers, so the pub-decl loop and
    // the local-symbol/enum-variant collectors below never see fixture text.
    let string_stripped_content = strip_string_spans(content);
    let decl_scan_content = strip_quote_macro_bodies(&string_stripped_content);
    let _string_lines = index_lines(&decl_scan_content);

    // public items - process with proper kind detection
    // rust_pub_decl_regexes() returns [fn, struct, enum, trait, type, union] in order
    let kinds = ["function", "struct", "enum", "trait", "type", "union"];

    // members of `extern "C" { ... }` blocks match the pub-fn
    // regex but are FFI declarations, not Rust functions with a testable body.
    // Compute extern-block byte spans (string bodies are already blanked in
    // `decl_scan_content`, so braces inside literals cannot unbalance
    // the match) and tag those exports `kind: "extern"` so coverage layers
    // can exclude them. `pub extern "C" fn foo() {}` (a real function with a
    // body) does NOT match: after the ABI string comes `fn`, not `{`.
    let extern_spans: Vec<(usize, usize)> = {
        let bytes = decl_scan_content.as_bytes();
        let is_ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
        let mut spans = Vec::new();
        let mut cursor = 0usize;
        while let Some(rel) = decl_scan_content[cursor..].find("extern") {
            let kw = cursor + rel;
            let kw_end = kw + "extern".len();
            cursor = kw_end;
            let bounded = (kw == 0 || !is_ident(bytes[kw - 1]))
                && (kw_end >= bytes.len() || !is_ident(bytes[kw_end]));
            if !bounded {
                continue;
            }
            // Skip whitespace and an optional ABI string (`"C"` - its body is
            // blanked by strip_string_spans, only the quotes remain).
            let mut i = kw_end;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && bytes[i] == b'"' {
                if let Some(close) = decl_scan_content[i + 1..].find('"') {
                    i += close + 2;
                }
                while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
            }
            if i >= bytes.len() || bytes[i] != b'{' {
                continue; // `extern crate`, `extern fn`, ... - not a block
            }
            // Brace-match the block body.
            let mut depth = 0i32;
            let mut j = i;
            while j < bytes.len() {
                match bytes[j] {
                    b'{' => depth += 1,
                    b'}' => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    _ => {}
                }
                j += 1;
            }
            if depth == 0 {
                spans.push((i, j));
                cursor = j;
            }
        }
        spans
    };
    let in_extern_block = |pos: usize| {
        extern_spans
            .iter()
            .any(|(open, close)| pos > *open && pos < *close)
    };

    for (regex, kind) in rust_pub_decl_regexes().iter().zip(kinds.iter()) {
        for caps in regex.captures_iter(&decl_scan_content) {
            if let Some(name) = caps.get(1) {
                let line = offset_to_line(&decl_scan_content, name.start());
                let name_str = name.as_str().to_string();
                let is_extern = *kind == "function" && in_extern_block(name.start());
                let kind: &str = if is_extern { "extern" } else { kind };

                // Extract params for functions (FFI externs declare them too)
                let params = if kind == "function" || is_extern {
                    extract_rust_fn_params(&decl_scan_content, name.end())
                } else {
                    Vec::new()
                };

                analysis.exports.push(ExportSymbol::with_params(
                    name_str,
                    kind,
                    "named",
                    Some(line),
                    params,
                ));
            }
        }
    }

    for regex in rust_pub_const_regexes() {
        for caps in regex.captures_iter(&decl_scan_content) {
            if let Some(name) = caps.get(1) {
                let line = offset_to_line(&decl_scan_content, name.start());
                analysis.exports.push(ExportSymbol::new(
                    name.as_str().to_string(),
                    "decl",
                    "named",
                    Some(line),
                ));
            }
        }
    }

    let exported_names: HashSet<String> = analysis.exports.iter().map(|e| e.name.clone()).collect();
    let lines: Vec<_> = content.lines().collect();
    let mut locals = collect_rust_local_symbols(&decl_scan_content, &lines, &exported_names);
    locals.extend(collect_rust_enum_variants(&decl_scan_content));
    for caps in regex_rust_mod_decl().captures_iter(&decl_scan_content) {
        if let Some(name) = caps.get(2) {
            let line = offset_to_line(&decl_scan_content, name.start());
            locals.push(LocalSymbol {
                name: name.as_str().into(),
                kind: "module".into(),
                line: Some(line),
                // Same wording as query::ModuleDeclaration::context() so a
                // where-symbol answer names WHAT it found, not just the line.
                context: format!("module declaration `mod {};`", name.as_str()),
                is_exported: lines
                    .get(line - 1)
                    .is_some_and(|s| s.trim_start().starts_with("pub ")),
            });
        }
    }
    locals.sort_by(|a, b| a.line.cmp(&b.line).then_with(|| a.name.cmp(&b.name)));
    locals.dedup_by(|a, b| a.line == b.line && a.name == b.name);
    if !locals.is_empty() {
        analysis.local_symbols = locals;
    }

    analysis.impl_methods = collect_impl_methods(content);
    analysis.log_messages = collect_rust_log_messages(content);

    collect_rust_signature_uses(&production_content, &mut analysis);

    let qualified_type_paths: Vec<_> = extract_struct_field_type_paths(&production_content)
        .into_iter()
        .map(|(path, offset)| (path, Some(offset_to_line(&production_content, offset))))
        .chain(
            analysis
                .signature_uses
                .iter()
                .map(|s| (s.type_name.clone(), s.line))
                .filter(|(t, _)| {
                    t.starts_with("crate::")
                        || t.starts_with("super::")
                        || t.starts_with("self::")
                        || t.matches("::").count() >= 2
                }),
        )
        .collect();
    for (path_str, line) in qualified_type_paths {
        let Some(first_char) = path_str.chars().next() else {
            continue;
        };
        if !(first_char.is_ascii_lowercase() || first_char == '_') {
            continue;
        }
        if path_str.starts_with("std::")
            || path_str.starts_with("core::")
            || path_str.starts_with("alloc::")
        {
            continue;
        }
        let head = path_str.split("::").next().unwrap_or(&path_str);
        let is_stdlib_alias = analysis.imports.iter().any(|imp| {
            (imp.source.starts_with("std")
                || imp.source.starts_with("core")
                || imp.source.starts_with("alloc")
                || imp.raw_path.starts_with("std::")
                || imp.raw_path.starts_with("core::")
                || imp.raw_path.starts_with("alloc::"))
                && imp
                    .symbols
                    .iter()
                    .any(|s| s.name == head || s.alias.as_deref() == Some(head))
        });
        if is_stdlib_alias {
            continue;
        }
        if analysis
            .imports
            .iter()
            .any(|e| e.source == path_str || e.raw_path == path_str)
        {
            continue;
        }
        let mut imp = ImportEntry::new(path_str.clone(), ImportKind::Static);
        imp.line = line;
        imp.raw_path = path_str.clone();
        imp.is_crate_relative = path_str.starts_with("crate::");
        imp.is_super_relative = path_str.starts_with("super::");
        imp.is_self_relative = path_str.starts_with("self::");
        if let Some(last) = path_str.rsplit("::").next()
            && !last.is_empty()
            && last != "self"
        {
            imp.symbols.push(crate::types::ImportSymbol {
                name: last.to_string(),
                alias: None,
                is_default: false,
            });
        }
        analysis.imports.push(imp);
    }

    // run the event regexes against comment/cfg-test-stripped
    // content so a doc comment (`/// window.emit("foo", ());`) or a
    // `#[cfg(test)] mod tests { ... }` body stops producing real events.
    // NOT string-stripped: a literal event name payload like `.emit("foo")`
    // must stay intact for `resolve_event`'s literal-detection branch.
    let _event_lines = index_lines(&event_scan_content);
    // Inspect the call's code position using owned source masks, but resolve
    // its argument from the original text. Blanking all strings before regex
    // matching would also erase genuine literal event names.
    let event_code = strip_string_spans(&event_scan_content);
    // The masks are byte-length preserving (a masked char becomes as many
    // spaces as its UTF-8 length), so byte offsets in `event_code` are byte
    // offsets in `event_scan_content`. Zipping char streams instead would
    // drift after the first multi-byte character in a string literal.
    let event_code_starts: HashSet<usize> = event_code
        .char_indices()
        .filter_map(|(offset, code)| (code == '.').then_some(offset))
        .collect();

    for caps in regex_event_const_rust().captures_iter(&event_scan_content) {
        if let (Some(name), Some(val)) = (caps.get(1), caps.get(2)) {
            analysis
                .event_consts
                .insert(name.as_str().to_string(), val.as_str().to_string());
        }
    }

    // Check if a token looks like a valid Tauri event name (not a Rust literal/keyword).
    // Returns true if the token should be filtered out (is NOT a valid event name).
    let is_invalid_event_identifier = |token: &str| -> bool {
        // Filter out Rust keywords and common literals
        const RUST_KEYWORDS: &[&str] = &[
            "true", "false", "None", "Some", "Ok", "Err", "self", "Self", "super", "crate",
        ];

        if RUST_KEYWORDS.contains(&token) {
            return true;
        }

        // Filter out tokens that look like module paths (contain ::)
        // These are likely enum variants or associated items, not event names
        if token.contains("::") {
            return true;
        }

        // Filter out single lowercase words that look like crate/module names
        // Valid event names typically use kebab-case, snake_case with underscores,
        // or have mixed case. Single lowercase words without separators are
        // more likely to be crate names (e.g., "gix", "tokio", "serde")
        if token.chars().all(|c| c.is_ascii_lowercase()) && token.len() <= 8 {
            return true;
        }

        // bare ALL_CAPS identifiers (PORT, MAX_RETRIES, ...)
        // are not string event names. By the time this closure runs,
        // `resolve_event` already checked `analysis.event_consts` for an
        // exact `const NAME: &str = "...";` match and found none — so an
        // ALL_CAPS token here is some other constant/variable (often a
        // non-str const, e.g. `const PORT: u16 = ...`), and
        // `server.listen(PORT)` must not become a listener for event "PORT".
        if token.chars().any(|c| c.is_ascii_alphabetic())
            && token.chars().all(|c| !c.is_ascii_lowercase())
        {
            return true;
        }

        // Filter out PascalCase identifiers without underscores or hyphens
        // These are likely type names (Mode, AppState, etc.) not event names.
        // Event names typically use kebab-case, snake_case, or SCREAMING_SNAKE_CASE.
        // A single PascalCase word is almost never an event name.
        if let Some(first) = token.chars().next()
            && first.is_ascii_uppercase()
        {
            // Check if it's a simple PascalCase identifier (no underscores/hyphens)
            let has_separator = token.contains('_') || token.contains('-');
            let is_all_caps = token.chars().all(|c| !c.is_ascii_lowercase());

            // Filter out if it's PascalCase without separators and not all caps
            if !has_separator && !is_all_caps {
                return true;
            }
        }

        false
    };

    let resolve_event = |token: &str| -> Option<(String, Option<String>, String, bool)> {
        let trimmed = token.trim();

        // Fold string literals before the `format!` scan. A raw string whose
        // text happens to contain `format!` is still that literal, not a
        // dynamic pattern.
        if let Some(name) = includes::parse_static_event_literal(trimmed) {
            return Some((
                name,
                Some(trimmed.to_string()),
                "literal".to_string(),
                false,
            ));
        }

        // Detect format! pattern - e.g., format!("event:{}", var) or &format!(...)
        if trimmed.contains("format!") {
            // Extract the format string pattern
            if let Some(start) = trimmed.find("format!(\"") {
                let after_paren = &trimmed[start + 9..]; // Skip 'format!("'
                if let Some(end) = after_paren.find('"') {
                    let pattern = &after_paren[..end];
                    // Replace {} placeholders with * for pattern matching
                    let normalized = pattern.replace("{}", "*").replace("{:?}", "*");
                    return Some((
                        normalized.clone(),
                        Some(format!("format!(\"{}\")", pattern)),
                        "dynamic".to_string(),
                        true, // is_dynamic
                    ));
                }
            }
            // Fallback for complex format patterns
            return Some((
                "dynamic-event:*".to_string(),
                Some(trimmed.to_string()),
                "dynamic".to_string(),
                true,
            ));
        }

        // The emit/listen regex still accepts a single-quoted token. Rust
        // character literals are one scalar; this only preserves that
        // historical capture for a quoted event name.
        if trimmed.starts_with('\'') && trimmed.ends_with('\'') && trimmed.len() >= 2 {
            let name = trimmed.trim_matches('\'').to_string();
            return Some((
                name,
                Some(trimmed.to_string()),
                "literal".to_string(),
                false,
            ));
        }

        // Check if it's a known const (bare or path-qualified `crate::events::EVT_X`)
        if let Some(val) = analysis.event_consts.get(trimmed).or_else(|| {
            trimmed
                .rsplit("::")
                .next()
                .and_then(|tail| analysis.event_consts.get(tail))
        }) {
            return Some((
                val.clone(),
                Some(trimmed.to_string()),
                "const".to_string(),
                false,
            ));
        }

        // Cross-crate SCREAMING_SNAKE_CASE path constant (`crate::events::EVT_READY`)
        if let Some(tail) = trimmed.rsplit("::").next()
            && trimmed.contains("::")
            && tail.len() >= 3
            && tail.contains('_')
            && tail
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        {
            return Some((
                tail.to_string(),
                Some(trimmed.to_string()),
                "const_ref".to_string(),
                false,
            ));
        }

        // An open `concat!`, another macro, or a turbofish fragment is not
        // an event identifier. Treating it as one invented a ghost emitter.
        if !is_plain_rust_ident(trimmed) {
            return None;
        }

        // For identifiers, apply filtering
        if is_invalid_event_identifier(trimmed) {
            return None;
        }

        Some((
            trimmed.to_string(),
            Some(trimmed.to_string()),
            "ident".to_string(),
            false,
        ))
    };

    // the Tauri emit surface is exactly these four methods.
    // `regex_event_emit_rust` matches ANY `.emit[_a-z]*(` though, so a
    // domain method like `self.emit_committed_apply_layout(committed)` also
    // matches, and its bare-identifier argument (`committed`) is not a
    // Tauri event — it just happens to look like one to the regex.
    const CANONICAL_EMIT_METHODS: &[&str] = &["emit", "emit_to", "emit_all", "emit_filter"];

    for caps in regex_event_emit_rust().captures_iter(&event_scan_content) {
        if !caps
            .get(0)
            .is_some_and(|m| event_code_starts.contains(&m.start()))
        {
            continue;
        }
        let full_match = caps.get(0).map(|m| m.as_str()).unwrap_or("");
        let method_name = full_match
            .trim_start_matches('.')
            .trim_start()
            .split('(')
            .next()
            .unwrap_or("")
            .trim();
        let is_canonical_method = CANONICAL_EMIT_METHODS.contains(&method_name);
        if !is_canonical_method {
            continue;
        }

        // `emit_to(target, event, payload)` names the receiving window first;
        // its event is the second argument. Parse the real argument list with
        // tree-sitter-rust so nested calls, comments, raw strings, char
        // literals, trailing commas, and turbofish commas stay syntax.
        let emit_to_args = if method_name == "emit_to" {
            let Some(open) = caps
                .get(0)
                .and_then(|m| full_match.find('(').map(|i| m.start() + i))
            else {
                continue;
            };
            match split_call_args(&event_scan_content, open) {
                Some(args) if args.len() >= 2 => Some(args),
                _ => continue,
            }
        } else {
            None
        };
        let event_token = match &emit_to_args {
            Some(args) => args[1].as_str(),
            None => match caps.name("target").map(|m| m.as_str()) {
                Some(t) => t,
                None => continue,
            },
        };
        let payload_opt = match &emit_to_args {
            Some(args) => Some(args[2..].join(", ")),
            None => caps
                .name("payload")
                .map(|p| p.as_str().trim().trim_end_matches(')').trim().to_string()),
        }
        .filter(|s| !s.is_empty());

        // Cross-file imported SCREAMING_SNAKE_CASE event const (e.g. `EVENT_LOCK_CHANGED`
        // imported via `use super::EVENT_LOCK_CHANGED`) resolves later against
        // snapshot-wide `event_consts`.
        let clean_token = event_token.trim();
        let imported_const_ref = if !analysis.event_consts.contains_key(clean_token)
            && clean_token.len() >= 3
            && clean_token.contains('_')
            && clean_token
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        {
            Some((
                clean_token.to_string(),
                Some(clean_token.to_string()),
                "const_ref".to_string(),
                false,
            ))
        } else {
            None
        };

        if let Some((name, raw_name, source_kind, is_dynamic)) =
            resolve_event(event_token).or(imported_const_ref)
        {
            let line = offset_to_line(
                &event_scan_content,
                caps.get(0).map(|m| m.start()).unwrap_or(0),
            );
            event_emits.push(EventRef {
                raw_name,
                name,
                line,
                kind: format!("emit_{}", source_kind),
                awaited: false,
                payload: payload_opt,
                is_dynamic,
                receiver: None,
            });
        }
    }
    for caps in regex_event_listen_rust().captures_iter(&event_scan_content) {
        if !caps
            .get(0)
            .is_some_and(|m| event_code_starts.contains(&m.start()))
        {
            continue;
        }
        if let Some(target) = caps.name("target") {
            // Skip if resolve_event filters out this identifier
            if let Some((name, raw_name, source_kind, is_dynamic)) = resolve_event(target.as_str())
            {
                let line = offset_to_line(
                    &event_scan_content,
                    caps.get(0).map(|m| m.start()).unwrap_or(0),
                );
                event_listens.push(EventRef {
                    raw_name,
                    name,
                    line,
                    kind: format!("listen_{}", source_kind),
                    awaited: false,
                    payload: None,
                    is_dynamic,
                    receiver: None,
                });
            }
        }
    }

    let tauri_scan = decl_scan_content.as_str();
    for caps in regex_tauri_command_fn().captures_iter(tauri_scan) {
        // The scan text has blank string bodies but the same byte offsets as
        // `content`. Values such as `rename = "..."` exist only in `content`.
        let attr_source = caps
            .get(1)
            .and_then(|m| content.get(m.range()))
            .unwrap_or_default();
        let attr_raw = attr_source.trim();
        let name_match = caps.get(2);
        let params = caps
            .name("params")
            .map(|p| tauri_scan[p.range()].trim().to_string())
            .filter(|s| !s.is_empty());

        if let Some(name) = name_match {
            let fn_name = name.as_str().to_string();
            let base_exposed_name = exposed_command_name(attr_raw, &fn_name);
            // Check if this is a plugin command (has root = "crate" attribute)
            let is_plugin_command = extract_plugin_name(attr_raw).is_some();

            // exposed_name is just the command name (without plugin prefix)
            // The plugin namespace is stored separately in plugin_name field
            // This matches frontend behavior: invoke('plugin:window|cmd') parses to name="cmd", plugin_name="window"
            let exposed_name = base_exposed_name;

            let line = offset_to_line(content, name.start());
            analysis.command_handlers.push(CommandRef {
                name: fn_name,
                exposed_name: Some(exposed_name),
                line,
                generic_type: extract_rename_all_tag(attr_raw),
                payload: params,
                plugin_name: if is_plugin_command {
                    plugin_identifier.clone()
                } else {
                    None
                },
                unconfirmed_import: false,
            });
        }
    }

    tauri::collect_wrapped_handlers(
        content,
        plugin_identifier.as_deref(),
        &mut analysis.command_handlers,
    );

    // Custom command macros (from .loctree/config.toml)
    if let Some(custom_regex) = regex_custom_command_fn(custom_command_macros) {
        for caps in custom_regex.captures_iter(content) {
            let attr_raw = caps.get(1).map(|m| m.as_str()).unwrap_or("").trim();
            let name_match = caps.get(2);
            let params = caps
                .name("params")
                .map(|p| p.as_str().trim().to_string())
                .filter(|s| !s.is_empty());

            if let Some(name) = name_match {
                let fn_name = name.as_str().to_string();
                // Avoid duplicates if both #[tauri::command] and custom macro are used
                if analysis.command_handlers.iter().any(|c| c.name == fn_name) {
                    continue;
                }
                let base_exposed_name = exposed_command_name(attr_raw, &fn_name);
                let is_plugin_command = extract_plugin_name(attr_raw).is_some();

                // exposed_name is just the command name (without plugin prefix)
                // The plugin namespace is stored separately in plugin_name field
                let exposed_name = base_exposed_name;

                let line = offset_to_line(content, name.start());
                analysis.command_handlers.push(CommandRef {
                    name: fn_name,
                    exposed_name: Some(exposed_name),
                    line,
                    generic_type: extract_rename_all_tag(attr_raw),
                    payload: params,
                    plugin_name: if is_plugin_command {
                        plugin_identifier.clone()
                    } else {
                        None
                    },
                    unconfirmed_import: false,
                });
            }
        }
    }

    // Tauri generate_handler! registrations
    // The generate_handler! macro may span multiple lines and contain #[cfg(...)] attributes.
    // We need to handle nested brackets by finding balanced pairs.
    for caps in regex_tauri_generate_handler().captures_iter(tauri_scan) {
        if let Some(list_match) = caps.get(1) {
            let start_pos = list_match.start();
            // Find the actual end by matching balanced brackets from the start
            let remaining = &content[start_pos..];
            let balanced_end = find_balanced_bracket(remaining);
            let raw = if balanced_end > 0 {
                &remaining[..balanced_end]
            } else {
                list_match.as_str()
            };
            // Strip #[...] attributes from the handler list
            let cleaned = strip_cfg_attributes(raw);
            for part in cleaned.split(',') {
                let ident = part.trim();
                if ident.is_empty() {
                    continue;
                }
                // Strip potential trailing generics or module qualifiers (foo::<T>, module::foo)
                // Use .last() to get the function name from paths like commands::foo::bar
                let base = ident
                    .split(|c: char| c == ':' || c.is_whitespace() || c == '<')
                    .rfind(|s| !s.is_empty())
                    .unwrap_or("")
                    .trim();
                if base.is_empty() {
                    continue;
                }
                // Basic Rust identifier check: starts with letter or '_', rest alphanumeric or '_'
                let mut chars = base.chars();
                if let Some(first) = chars.next() {
                    if !(first.is_ascii_alphabetic() || first == '_') {
                        continue;
                    }
                    if chars.any(|ch| !(ch.is_ascii_alphanumeric() || ch == '_')) {
                        continue;
                    }
                    if !analysis
                        .tauri_registered_handlers
                        .contains(&base.to_string())
                    {
                        analysis.tauri_registered_handlers.push(base.to_string());
                    }
                }
            }
        }
    }

    analysis.event_emits = event_emits;
    analysis.channel_ops = channels::collect_channel_ops(content);
    analysis.event_listens = event_listens;

    // Route syntax spans must refer to the original, unshortened source.
    analysis.routes = crate::semantic::rust::rust_routes::detect_axum_routes(content);

    // Detect Rust entry points using proper regex (not contains - avoids false positives in comments/strings)
    if regex_rust_fn_main().is_match(content) {
        analysis.entry_points.push("main".to_string());
    }
    if regex_rust_async_main_attr().is_match(content)
        && !analysis.entry_points.contains(&"async_main".to_string())
    {
        analysis.entry_points.push("async_main".to_string());
    }

    // Detect path-qualified calls like `module::function()` or `Type::method()`
    // These are function calls via module path without explicit `use` import.
    // Pattern: `::<identifier>(` or `::<Identifier>{` or `::<Identifier><`
    // This catches: command::branch::handle(), OutputChannel::new(), etc.
    extract_path_qualified_calls(&production_content, &mut analysis.local_uses);

    // Detect type alias qualified paths like `io::Result`, `fs::File`, etc.
    // This handles cases where a module is imported but types from that module
    // are used via qualified paths (e.g., `use std::io; fn foo() -> io::Result<()>`)
    // This reduces false positives by ~15% for Rust codebases
    extract_type_alias_qualified_paths(content, &analysis.imports, &mut analysis.local_uses);

    // Detect bare function calls like `func_name(...)` in the same file.
    // Definition sites (`fn foo(`) are excluded inside the extractor so a
    // Rust `pub fn` does not count as its own callsite.
    extract_bare_function_calls(&production_content, &mut analysis.local_uses);

    // Detect type names used in struct/enum field definitions
    // This catches types like Vec<DiffEdge>, Option<HubFile>, etc. that are used
    // as field types within the same file - they count as "local uses" of those types
    extract_struct_field_types(content, &mut analysis.local_uses);

    // Keep function bodies for usage detection. Comments and string contents
    // are both blanked while preserving source locations.
    let usage_scan_content = &string_stripped_content;

    // Detect identifiers used in expressions and variable declarations
    // This catches const/static usage like `create_buffer::<BUFFER_SIZE>()`
    // and type usage in let bindings like `let x: SomeType = ...`
    extract_identifier_usages(usage_scan_content, &mut analysis.local_uses);

    // Detect identifiers used as function arguments like `func(CONST_NAME)`
    // This catches const/static usage passed as arguments to functions
    extract_function_arguments(content, &mut analysis.local_uses);

    // Fallback: treat any identifier mention (excluding keywords) as a local use.
    // This plugs gaps where complex patterns (const tables, enum variants, nested types)
    // might not be caught by the structured extractors above.
    collect_identifier_mentions(usage_scan_content, &mut analysis.local_uses);

    // Remove standard library/common types from local uses to avoid false positives
    // in same-file usage checks.
    const SKIP_STD_TYPES: &[&str] = &[
        "Vec", "Option", "Result", "String", "HashMap", "Box", "Arc", "Rc",
    ];
    analysis
        .local_uses
        .retain(|u| !SKIP_STD_TYPES.contains(&u.as_str()));

    if !analysis.local_uses.is_empty() {
        let usage_names: HashSet<String> = analysis.local_uses.iter().cloned().collect();
        // scan the comment/string-stripped twin, not raw
        // `content` — otherwise a token inside a `//!` doc comment or a
        // string literal (e.g. `tagmap`'s `pdu`/`length` junk) becomes a
        // SymbolUsage. Line numbers stay correct because both stripping
        // passes preserve line boundaries.
        let lines: Vec<&str> = usage_scan_content.lines().collect();
        const MAX_USAGES_PER_FILE: usize = usize::MAX;
        let usages = collect_symbol_usages_from_lines(&lines, &usage_names, MAX_USAGES_PER_FILE);
        if !usages.is_empty() {
            analysis.symbol_usages = usages;
        }
    }

    analysis
}

pub(super) fn extract_rename_all_tag(attr_raw: &str) -> Option<String> {
    let compact: String = attr_raw.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.contains("rename_all=\"snake_case\"") || compact.contains("rename_all='snake_case'")
    {
        Some("rename_all=snake_case".to_string())
    } else if compact.contains("rename_all=\"camelCase\"")
        || compact.contains("rename_all='camelCase'")
    {
        Some("rename_all=camelCase".to_string())
    } else {
        None
    }
}

/// Split the top-level arguments of the call whose `(` sits at byte `open`.
///
/// Argument boundaries come from the Rust grammar (the same tree-sitter
/// grammar the channel and route sensors use). Comments, raw strings,
/// character literals, `concat!`, trailing commas and turbofish commas are
/// syntax, not separators. Returns `None` when the call does not close
/// within a bounded window, so a malformed or truncated file never turns
/// into a guess.
fn split_call_args(src: &str, open: usize) -> Option<Vec<String>> {
    const MAX_CALL_BYTES: usize = 8 * 1024;
    let rest = src.get(open..)?;
    if !rest.starts_with('(') {
        return None;
    }
    // `MAX_CALL_BYTES` can land inside a multibyte character later in the
    // file. Floor to a char boundary so the slice never panics.
    let window = rest.floor_char_boundary(rest.len().min(MAX_CALL_BYTES));
    // ASCII prefix, so `PREFIX.len()` is the byte offset of the call's `(`.
    const PREFIX: &str = "fn __probe(){let _=f";
    let snippet = format!("{PREFIX}{}", &rest[..window]);
    let mut parser = tree_sitter::Parser::new();
    if parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .is_err()
    {
        return None;
    }
    let tree = parser.parse(&snippet, None)?;
    let args = find_arguments_starting_at(tree.root_node(), PREFIX.len())?;
    if !call_arguments_complete(args) {
        return None;
    }
    let mut cursor = args.walk();
    let mut out = Vec::new();
    for child in args.named_children(&mut cursor) {
        if matches!(child.kind(), "line_comment" | "block_comment") {
            continue;
        }
        out.push(snippet[child.byte_range()].trim().to_string());
    }
    Some(out)
}

fn find_arguments_starting_at(
    node: tree_sitter::Node<'_>,
    open_byte: usize,
) -> Option<tree_sitter::Node<'_>> {
    if node.kind() == "arguments" && node.start_byte() == open_byte {
        return Some(node);
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.end_byte() <= open_byte {
            continue;
        }
        if child.start_byte() > open_byte {
            break;
        }
        if let Some(found) = find_arguments_starting_at(child, open_byte) {
            return Some(found);
        }
    }
    None
}

fn call_arguments_complete(args: tree_sitter::Node<'_>) -> bool {
    if args.is_error() || args.is_missing() || args.has_error() {
        return false;
    }
    let mut cursor = args.walk();
    args.children(&mut cursor)
        .any(|child| child.kind() == ")" && !child.is_missing())
}

/// A Rust identifier, including a raw identifier (`r#type`). Expressions,
/// macros and paths are not identifiers.
fn is_plain_rust_ident(token: &str) -> bool {
    let token = token
        .strip_prefix("r#")
        .filter(|rest| !rest.is_empty())
        .unwrap_or(token);
    let mut chars = token.chars();
    match chars.next() {
        Some(c) if c == '_' || c.is_ascii_alphabetic() => {}
        _ => return false,
    }
    chars.all(|c| c == '_' || c.is_ascii_alphanumeric())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rust_facts_keep_source_lines_after_attributes_and_trivia() {
        let content = r#"#[allow(unused_imports)]

/* public façade */
pub use crate::api::{First, Second as Alias};

#[cfg(test)]
// Tests use a separate source file.
mod fixtures;

pub struct Public {
    // Field dependencies can be indirect.
    field: crate::fields::Field,
}

impl crate::contracts::Contract
    for crate::models::Model {}

#[inline]
// Another comment between the attribute and the signature.
pub fn from_input(input: crate::inputs::Input) {}
"#;
        let analysis = analyze_rust_file(content, "src/lib.rs".into(), &[]);
        for (source, line) in [
            ("crate::api", 4),
            ("mod::fixtures", 8),
            ("cfg-test-mod::fixtures", 8),
            ("crate::fields::Field", 12),
            ("crate::contracts::Contract", 15),
            ("crate::models::Model", 16),
            ("crate::inputs::Input", 20),
        ] {
            assert!(
                analysis
                    .imports
                    .iter()
                    .any(|import| import.source == source && import.line == Some(line)),
                "expected {source} at line {line}: {:?}",
                analysis.imports
            );
        }
        for (name, line) in [
            ("First", 4),
            ("Alias", 4),
            ("Public", 10),
            ("from_input", 20),
        ] {
            assert!(
                analysis
                    .exports
                    .iter()
                    .any(|export| export.name == name && export.line == Some(line)),
                "expected {name} at line {line}: {:?}",
                analysis.exports
            );
        }
        assert_eq!(analysis.signature_uses[0].line, Some(20));
    }

    #[test]
    fn impl_method_extraction_records_inherent_trait_async_and_visibility() {
        let content = r#"
pub struct Worker;
impl Worker {
    pub async fn run(&self) {}
    pub(crate) fn helper(&self) {}
    fn private(&self) {}
}

impl std::fmt::Display for Worker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        Ok(())
    }
}
"#;
        let analysis = analyze_rust_file(content, "src/lib.rs".to_string(), &[]);
        let run = analysis
            .impl_methods
            .iter()
            .find(|method| method.name == "run" && method.qualifier == "Worker")
            .expect("run method");
        assert!(run.is_async);
        assert!(matches!(run.visibility, crate::types::Visibility::Public));
        assert_eq!(run.line, Some(4));
        assert!(
            analysis
                .impl_methods
                .iter()
                .any(|method| method.name == "helper"
                    && matches!(method.visibility, crate::types::Visibility::Crate))
        );
        assert!(
            analysis
                .impl_methods
                .iter()
                .any(|method| method.name == "fmt"
                    && method.line == Some(10)
                    && method.trait_qualifier.as_deref() == Some("std::fmt::Display"))
        );
    }

    #[test]
    fn log_macro_extraction_records_levels_and_function_context() {
        let content = r#"
fn run() {
    tracing::info!("starting {}", 1);
    warn!(target: "loctree", "careful");
    eprintln!("bad");
    panic!("boom");
}
"#;
        let analysis = analyze_rust_file(content, "src/lib.rs".to_string(), &[]);
        assert!(
            analysis
                .log_messages
                .iter()
                .any(|msg| msg.format_string == "starting {}"
                    && matches!(msg.level, crate::types::LogLevel::Info)
                    && msg.function_context.as_deref() == Some("run"))
        );
        assert!(
            analysis
                .log_messages
                .iter()
                .any(|msg| msg.format_string == "careful"
                    && matches!(msg.level, crate::types::LogLevel::Warn))
        );
        assert!(
            analysis
                .log_messages
                .iter()
                .any(|msg| msg.format_string == "boom"
                    && matches!(msg.level, crate::types::LogLevel::Panic))
        );
    }

    #[test]
    fn rust_local_symbols_and_usages() {
        let content = r#"
fn helper() {}

struct LocalType;

pub fn public_fn() {
    helper();
}

fn call_local() {
    helper();
    let _x = LocalType;
}
"#;

        let analysis = analyze_rust_file(content, "sample.rs".to_string(), &[]);
        assert!(
            analysis.local_symbols.iter().any(|s| s.name == "helper"),
            "helper should be in local_symbols"
        );
        assert!(
            analysis.local_symbols.iter().any(|s| s.name == "LocalType"),
            "LocalType should be in local_symbols"
        );
        assert!(
            !analysis.local_symbols.iter().any(|s| s.name == "public_fn"),
            "public_fn should be exported, not local"
        );
        assert!(
            analysis.symbol_usages.iter().any(|u| u.name == "helper"),
            "helper should appear in symbol_usages"
        );
    }

    #[test]
    fn rust_pub_fn_without_callers_is_dead() {
        let content = r#"
pub fn orphan() {}
pub fn live() {}
fn caller() {
    live();
}
"#;
        let analysis = analyze_rust_file(content, "src/helpers.rs".to_string(), &[]);
        assert!(
            analysis.exports.iter().any(|e| e.name == "orphan"),
            "orphan must be an export: {:?}",
            analysis.exports
        );
        assert!(
            !analysis.local_uses.iter().any(|n| n == "orphan"),
            "pub fn definition must not count as its own callsite: {:?}",
            analysis.local_uses
        );
        assert!(
            analysis.local_uses.iter().any(|n| n == "live"),
            "live must remain a local use: {:?}",
            analysis.local_uses
        );

        let dead = crate::analyzer::dead_parrots::find_dead_exports(
            std::slice::from_ref(&analysis),
            false,
            None,
            crate::analyzer::dead_parrots::DeadFilterConfig::default(),
        );
        assert!(
            dead.iter().any(|d| d.symbol == "orphan"),
            "orphan pub fn with no callers must be dead: {dead:?}"
        );
        assert!(
            !dead.iter().any(|d| d.symbol == "live"),
            "called pub fn must not be dead: {dead:?}"
        );
    }

    #[test]
    fn symbol_context_preserves_multibyte_literals_and_module_lines() {
        let source =
            "const LABEL: &str = \"żółw\";\nmod app;\nenum Mode {\n    Quiet = 'ą' as isize,\n}";
        let file = analyze_rust_file(source, "src/lib.rs".into(), &[]);
        // The point of this fixture: multi-byte literals before a declaration
        // must not shift its anchored line. Context keeps the typed shape
        // (`module declaration …`, `enum variant Owner::Name`) consumers
        // parse; only plain locals carry the raw source line.
        for (name, kind, line, context) in [
            ("LABEL", "const", 1, "const LABEL: &str = \"żółw\";"),
            ("app", "module", 2, "module declaration `mod app;`"),
            ("Quiet", "enum_variant", 4, "enum variant Mode::Quiet"),
        ] {
            let item = file
                .local_symbols
                .iter()
                .find(|s| s.name == name && s.kind == kind)
                .unwrap();
            assert_eq!(item.line, Some(line));
            assert_eq!(item.context, context);
        }
    }

    #[test]
    fn rust_enum_variants_are_indexed_with_honest_kind_and_owner() {
        let content = r#"
#[derive(clap::Subcommand)]
pub enum Commands {
    #[command(alias = "conv")]
    Conversations,
    Extract { path: String },
    Claims(u8),
    Results = 7,
}
"#;

        let analysis = analyze_rust_file(content, "src/main.rs".to_string(), &[]);
        for (name, line) in [
            ("Conversations", 5),
            ("Extract", 6),
            ("Claims", 7),
            ("Results", 8),
        ] {
            let variant = analysis
                .local_symbols
                .iter()
                .find(|symbol| symbol.name == name)
                .unwrap_or_else(|| panic!("{name} should be indexed as an enum variant"));
            assert_eq!(variant.kind, "enum_variant");
            assert_eq!(variant.line, Some(line));
            assert_eq!(variant.context, format!("enum variant Commands::{name}"));
        }
    }

    #[test]
    fn rust_local_fn_modifiers_resolve_to_local_symbols() {
        // Regression: private fns carrying leading modifiers must land in
        // local_symbols so `where-symbol`/`body` can resolve them. The buggy
        // prefix `(?:async|const|unsafe\s+)*` only consumed trailing whitespace
        // after `unsafe`, so `async fn`/`const fn` (and combos) fell through and
        // became invisible to the structural resolver while staying visible to
        // the literal scanner. `extern "C" fn` had no branch at all.
        let content = r#"
async fn run_agent_send_with_fallback() {}

const fn const_helper() -> u8 { 0 }

extern "C" fn extern_helper() {}

async unsafe fn async_unsafe_helper() {}

unsafe fn unsafe_helper() {}
"#;

        let analysis = analyze_rust_file(content, "sample.rs".to_string(), &[]);
        for name in [
            "run_agent_send_with_fallback",
            "const_helper",
            "extern_helper",
            "async_unsafe_helper",
            "unsafe_helper",
        ] {
            assert!(
                analysis.local_symbols.iter().any(|s| s.name == name),
                "{name} should be in local_symbols"
            );
        }
    }

    #[test]
    fn rust_pub_fn_modifiers_resolve_to_exports() {
        // Regression: a `pub` fn carrying leading
        // modifiers must land in `exports`, not leak into `local_symbols` where it
        // would be mislabeled private. The `pub` fn regex's modifier group
        // `(?:(?:async|const|unsafe)\s+)*` had no `extern` branch, so
        // `pub extern "C" fn` (an FFI export whose consumers loctree can never see)
        // fell through to local_symbols and became a prime false-positive dead-code
        // candidate. `async`/`const`/`unsafe` were already covered; this locks the
        // full matrix end-to-end.
        let content = r#"
pub async fn pub_async_export() {}

pub const fn pub_const_export() -> u8 { 0 }

pub unsafe fn pub_unsafe_export() {}

pub extern "C" fn pub_extern_export() {}

pub extern fn pub_extern_default_abi() {}

pub fn pub_plain_export() {}
"#;

        let analysis = analyze_rust_file(content, "pubmods.rs".to_string(), &[]);
        for name in [
            "pub_async_export",
            "pub_const_export",
            "pub_unsafe_export",
            "pub_extern_export",
            "pub_extern_default_abi",
            "pub_plain_export",
        ] {
            assert!(
                analysis.exports.iter().any(|e| e.name == name),
                "{name} should be in exports, not leaked to local_symbols"
            );
            assert!(
                !analysis.local_symbols.iter().any(|s| s.name == name),
                "{name} is a pub export and must not appear in local_symbols"
            );
        }
    }

    /// members of an `extern "C" { ... }` block are FFI
    /// declarations - they export with `kind == "extern"` so coverage layers
    /// can exclude them from testable-export gaps. `pub extern "C" fn`
    /// (a real function WITH a body) keeps `kind == "function"`.
    #[test]
    fn extern_block_members_export_as_extern_kind() {
        let content = r#"
extern "C" {
    pub fn ax_copy_value(element: *const u8) -> i32;
    pub fn ax_release(obj: *mut u8);
}

pub extern "C" fn exported_with_body() -> i32 { 42 }

pub fn plain_fn() {}

pub struct PlainStruct;
"#;
        let analysis = analyze_rust_file(content, "ffi.rs".to_string(), &[]);

        for name in ["ax_copy_value", "ax_release"] {
            let export = analysis
                .exports
                .iter()
                .find(|e| e.name == name)
                .unwrap_or_else(|| panic!("{name} should be exported"));
            assert_eq!(
                export.kind, "extern",
                "extern-block member {name} must be kind=extern"
            );
        }
        for name in ["exported_with_body", "plain_fn"] {
            let export = analysis
                .exports
                .iter()
                .find(|e| e.name == name)
                .unwrap_or_else(|| panic!("{name} should be exported"));
            assert_eq!(
                export.kind, "function",
                "{name} is a real function and must stay kind=function"
            );
        }
        let strukt = analysis
            .exports
            .iter()
            .find(|e| e.name == "PlainStruct")
            .expect("struct should be exported");
        assert_eq!(strukt.kind, "struct");
    }

    #[test]
    fn build_script_include_edges() {
        use crate::analyzer::resolvers::resolve_rust_import;
        use crate::impact::{ImpactOptions, analyze_impact};
        use crate::snapshot::{GraphEdge, Snapshot};
        use crate::types::ImportResolutionKind;

        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let src_dir = root.join("src");
        let data_dir = root.join("data");
        let plugins_dir = root.join("plugins");
        std::fs::create_dir_all(&src_dir).expect("create src dir");
        std::fs::create_dir_all(&data_dir).expect("create data dir");
        std::fs::create_dir_all(&plugins_dir).expect("create plugins dir");

        // 1. Fixture: const S: &str = include_str!("../data/x.json")
        let x_json = data_dir.join("x.json");
        std::fs::write(&x_json, r#"{"test": true}"#).expect("write x.json");

        let icon_png = data_dir.join("icon.png");
        std::fs::write(&icon_png, [0u8, 1, 2, 3]).expect("write icon.png");

        let wasm_file = plugins_dir.join("session-manager.wasm");
        std::fs::write(&wasm_file, [0x00, 0x61, 0x73, 0x6d]).expect("write wasm");

        let schema_sql = root.join("schema.sql");
        std::fs::write(&schema_sql, "CREATE TABLE users (id INTEGER);").expect("write schema.sql");

        let license = root.join("LICENSE");
        std::fs::write(&license, "MIT").expect("write LICENSE");

        let main_rs_path = src_dir.join("main.rs");
        let main_content = r#"
const S: &str = include_str!("../data/x.json");
const B: &[u8] = include_bytes!("../data/icon.png");
const L: &str = include_str!("LICENSE");
const DYN: &str = include_str!(UNRESOLVED_DYNAMIC_VAR);
fn main() {}
"#;
        std::fs::write(&main_rs_path, main_content).expect("write main.rs");

        // Analyze src/main.rs
        let analysis_main = analyze_rust_file(main_content, "src/main.rs".to_string(), &[]);

        // Acceptance Check 1: include_str!("../data/x.json") has an import entry and resolves
        let imp_x = analysis_main
            .imports
            .iter()
            .find(|i| i.source == "../data/x.json")
            .expect("include_str import for ../data/x.json must exist");
        assert_eq!(imp_x.kind, ImportKind::Static);

        let resolved_x = resolve_rust_import(&imp_x.source, &main_rs_path, &src_dir, root);
        assert_eq!(resolved_x.as_deref(), Some("data/x.json"));

        // Acceptance Check 1b: bare extensionless include (include_str!("LICENSE"))
        // resolves against the crate/repo roots — no slash or dot required.
        let imp_license = analysis_main
            .imports
            .iter()
            .find(|i| i.source == "LICENSE")
            .expect("include_str import for LICENSE must exist");
        let resolved_license =
            resolve_rust_import(&imp_license.source, &main_rs_path, &src_dir, root);
        assert_eq!(resolved_license.as_deref(), Some("LICENSE"));

        // Report a variable path as unresolved instead of dropping the import.
        let imp_dyn = analysis_main
            .imports
            .iter()
            .find(|i| i.source == "UNRESOLVED_DYNAMIC_VAR")
            .expect("include_str with variable must produce explicit import entry");
        assert_eq!(imp_dyn.kind, ImportKind::Dynamic);
        assert_eq!(imp_dyn.resolution, ImportResolutionKind::Dynamic);
        assert!(imp_dyn.resolved_path.is_none());
        assert!(
            analysis_main
                .dynamic_imports
                .contains(&"UNRESOLVED_DYNAMIC_VAR".to_string())
        );

        // Also check include_bytes!
        let imp_bytes = analysis_main
            .imports
            .iter()
            .find(|i| i.source == "../data/icon.png")
            .expect("include_bytes import for ../data/icon.png must exist");
        let resolved_bytes = resolve_rust_import(&imp_bytes.source, &main_rs_path, &src_dir, root);
        assert_eq!(resolved_bytes.as_deref(), Some("data/icon.png"));

        // Check build.rs
        let build_rs_path = root.join("build.rs");
        let build_content = r#"
fn main() {
    println!("cargo:rerun-if-changed=plugins/session-manager.wasm");
    println!("cargo:rerun-if-changed=build.rs");
    let wasm = std::fs::read("plugins/session-manager.wasm");
    let schema = fs::read_to_string("schema.sql");
    let dyn_wasm = fs::read(DYNAMIC_PLUGIN_PATH);
}
"#;
        std::fs::write(&build_rs_path, build_content).expect("write build.rs");

        let analysis_build = analyze_rust_file(build_content, "build.rs".to_string(), &[]);

        // Check rerun-if-changed / fs_read edges
        let imp_wasm = analysis_build
            .imports
            .iter()
            .find(|i| i.source == "plugins/session-manager.wasm")
            .expect("plugins/session-manager.wasm must be in build.rs imports");
        let resolved_wasm = resolve_rust_import(&imp_wasm.source, &build_rs_path, root, root);
        assert_eq!(
            resolved_wasm.as_deref(),
            Some("plugins/session-manager.wasm")
        );

        let imp_schema = analysis_build
            .imports
            .iter()
            .find(|i| i.source == "schema.sql")
            .expect("schema.sql must be in build.rs imports");
        let resolved_schema = resolve_rust_import(&imp_schema.source, &build_rs_path, root, root);
        assert_eq!(resolved_schema.as_deref(), Some("schema.sql"));

        // Build.rs self-dependency must be absent
        assert!(
            !analysis_build
                .imports
                .iter()
                .any(|i| i.source == "build.rs"),
            "build.rs must not import itself"
        );

        // Dynamic file read in build.rs
        let imp_build_dyn = analysis_build
            .imports
            .iter()
            .find(|i| i.source == "DYNAMIC_PLUGIN_PATH")
            .expect("DYNAMIC_PLUGIN_PATH must be in build.rs imports as dynamic");
        assert_eq!(imp_build_dyn.kind, ImportKind::Dynamic);
        assert_eq!(imp_build_dyn.resolution, ImportResolutionKind::Dynamic);
        assert!(
            analysis_build
                .dynamic_imports
                .contains(&"DYNAMIC_PLUGIN_PATH".to_string())
        );

        // Impact verification on snapshot
        let mut snapshot = Snapshot::new(vec![root.display().to_string()]);
        snapshot.edges.push(GraphEdge {
            from: "src/main.rs".to_string(),
            to: resolved_x.clone().unwrap(),
            label: "import".to_string(),
        });
        snapshot.edges.push(GraphEdge {
            from: "src/main.rs".to_string(),
            to: resolved_bytes.unwrap(),
            label: "import".to_string(),
        });
        snapshot.edges.push(GraphEdge {
            from: "build.rs".to_string(),
            to: resolved_wasm.unwrap(),
            label: "import".to_string(),
        });
        snapshot.edges.push(GraphEdge {
            from: "build.rs".to_string(),
            to: resolved_schema.unwrap(),
            label: "import".to_string(),
        });

        let impact_x = analyze_impact(&snapshot, "data/x.json", &ImpactOptions::default());
        assert_eq!(impact_x.direct_consumers.len(), 1);
        assert_eq!(impact_x.direct_consumers[0].file, "src/main.rs");

        let impact_wasm = analyze_impact(
            &snapshot,
            "plugins/session-manager.wasm",
            &ImpactOptions::default(),
        );
        assert_eq!(impact_wasm.direct_consumers.len(), 1);
        assert_eq!(impact_wasm.direct_consumers[0].file, "build.rs");

        let impact_schema = analyze_impact(&snapshot, "schema.sql", &ImpactOptions::default());
        assert_eq!(impact_schema.direct_consumers.len(), 1);
        assert_eq!(impact_schema.direct_consumers[0].file, "build.rs");

        // End-to-end scan_roots test
        let parsed = crate::args::ParsedArgs::default();
        let py_stdlib = std::collections::HashSet::new();
        let scan_cfg = crate::analyzer::root_scan::ScanConfig {
            roots: &[root.to_path_buf()],
            parsed: &parsed,
            extensions: None,
            focus_set: &None,
            exclude_set: &None,
            ignore_exact: std::collections::HashSet::new(),
            ignore_prefixes: Vec::new(),
            py_stdlib: &py_stdlib,
            cached_analyses: None,
            collect_edges: true,
            custom_command_macros: &[],
            command_detection: crate::analyzer::ast_js::CommandDetectionConfig::default(),
        };
        let scan_results = crate::analyzer::root_scan::scan_roots(scan_cfg).expect("scan_roots");
        let ctx = &scan_results.contexts[0];
        let has_edge_to_x = ctx
            .graph_edges
            .iter()
            .any(|(from, to, _)| from.ends_with("main.rs") && to.ends_with("data/x.json"));
        assert!(
            has_edge_to_x,
            "scan_roots must produce graph edge to data/x.json: {:?}",
            ctx.graph_edges
        );
    }

    #[test]
    fn raw_string_fixture_pub_fn_is_not_a_real_export_or_local() {
        // A `pub fn hello() {}` embedded in a raw-string fixture literal
        // (e.g. a test file holding a sample source) must never be treated
        // as a real declaration by the raw-content pub-decl regex loop.
        let content = r##"
pub fn real() {}

const FIXTURE: &str = r#"
pub fn hello() {}
"#;
"##;
        let analysis = analyze_rust_file(content, "sample.rs".to_string(), &[]);
        assert!(
            analysis.exports.iter().any(|e| e.name == "real"),
            "real must be exported: {:?}",
            analysis.exports
        );
        assert!(
            !analysis.exports.iter().any(|e| e.name == "hello"),
            "hello inside a raw-string fixture body must not be exported: {:?}",
            analysis.exports
        );
        assert!(
            !analysis.local_symbols.iter().any(|s| s.name == "hello"),
            "hello inside a raw-string fixture body must not be a local symbol either: {:?}",
            analysis.local_symbols
        );
    }

    #[test]
    fn use_as_alias_splits_symbol_name_and_alias() {
        let content = r#"
use crate::os::home_unix as platform;
"#;
        let analysis = analyze_rust_file(content, "sample.rs".to_string(), &[]);
        let imp = analysis
            .imports
            .iter()
            .find(|i| i.source.contains("home_unix"))
            .unwrap_or_else(|| {
                panic!(
                    "import for crate::os::home_unix must exist: {:?}",
                    analysis.imports
                )
            });
        assert!(
            !imp.source.contains(" as "),
            "imp.source must not carry the raw ` as alias` suffix (breaks resolve_rust_import): {:?}",
            imp.source
        );
        let sym = imp
            .symbols
            .iter()
            .find(|s| s.name == "home_unix")
            .unwrap_or_else(|| panic!("symbol name must be home_unix, got: {:?}", imp.symbols));
        assert_eq!(sym.alias.as_deref(), Some("platform"));
    }

    #[test]
    fn brace_nested_use_group_has_no_brace_polluted_symbols() {
        let content = r#"
use std::{fs, process::{Command, Stdio}};
"#;
        let analysis = analyze_rust_file(content, "sample.rs".to_string(), &[]);
        let imp = analysis
            .imports
            .iter()
            .find(|i| i.source == "std")
            .unwrap_or_else(|| panic!("import for std must exist: {:?}", analysis.imports));
        let mut names: Vec<&str> = imp.symbols.iter().map(|s| s.name.as_str()).collect();
        names.sort();
        assert_eq!(names, vec!["Command", "Stdio", "fs"]);
        assert!(
            !names.iter().any(|n| n.contains(['{', '}'])),
            "no import symbol name may contain a brace: {:?}",
            names
        );
    }

    #[test]
    fn doc_comment_and_string_literal_tokens_are_not_symbol_usages() {
        let content = r#"//! mentions pdu_helper
fn pdu_helper() {}

fn caller() {
    pdu_helper();
}

fn use_string() {
    let s = "spawn_thing";
    println!("{}", s);
}

fn spawn_thing() {}

fn other() {
    spawn_thing();
}
"#;
        let analysis = analyze_rust_file(content, "sample.rs".to_string(), &[]);

        // Real callsites must still register as SymbolUsage entries.
        assert!(
            analysis
                .symbol_usages
                .iter()
                .any(|u| u.name == "pdu_helper" && u.context.contains("pdu_helper();")),
            "real callsite for pdu_helper must remain a SymbolUsage: {:?}",
            analysis.symbol_usages
        );
        assert!(
            analysis
                .symbol_usages
                .iter()
                .any(|u| u.name == "spawn_thing" && u.context.contains("spawn_thing();")),
            "real callsite for spawn_thing must remain a SymbolUsage: {:?}",
            analysis.symbol_usages
        );

        // A `//!` doc comment mentioning a name is not a usage site.
        assert!(
            !analysis
                .symbol_usages
                .iter()
                .any(|u| u.context.starts_with("//!")),
            "doc comment line must not produce a SymbolUsage: {:?}",
            analysis.symbol_usages
        );
        // A string literal containing a name is not a usage site.
        assert!(
            !analysis
                .symbol_usages
                .iter()
                .any(|u| u.context.contains("\"spawn_thing\"")),
            "string literal must not produce a SymbolUsage: {:?}",
            analysis.symbol_usages
        );
    }

    #[test]
    fn non_canonical_emit_method_with_bare_ident_is_not_an_event() {
        let content = r#"
struct Layout;
impl Layout {
    fn emit_committed_apply_layout(&self, committed: bool) {}
}
fn apply(layout: &Layout, committed: bool) {
    layout.emit_committed_apply_layout(committed);
}
"#;
        let analysis = analyze_rust_file(content, "src/layout.rs".to_string(), &[]);
        assert!(
            analysis.event_emits.is_empty(),
            "bare identifier arg to a non-canonical emit-like method must not become an event: {:?}",
            analysis.event_emits
        );
    }

    #[test]
    fn bare_all_caps_identifier_listen_arg_is_not_an_event() {
        let content = r#"
struct Server;
impl Server {
    fn listen(&self, port: u16) {}
}
fn start(server: &Server) {
    const PORT: u16 = 8080;
    server.listen(PORT);
}
"#;
        let analysis = analyze_rust_file(content, "src/server.rs".to_string(), &[]);
        assert!(
            analysis.event_listens.is_empty(),
            "bare ALL_CAPS identifier listen arg must not become an event: {:?}",
            analysis.event_listens
        );
    }

    #[test]
    fn doc_comment_emit_call_is_not_an_event() {
        let content = r#"
/// window.emit("foo", ());
fn noop() {}
"#;
        let analysis = analyze_rust_file(content, "src/doc.rs".to_string(), &[]);
        assert!(
            analysis.event_emits.is_empty(),
            "emit() call inside a doc comment must not become an event: {:?}",
            analysis.event_emits
        );
    }
    #[test]
    fn non_canonical_emit_method_with_string_literal_is_not_an_event() {
        // `self.emit_status("ready")` is a domain method, not the
        // Tauri emit surface — a string-literal argument must not promote it.
        let content = r#"
struct S;
impl S {
    fn emit_status(&self, status: &str) {}
    fn run(&self) {
        self.emit_status("ready");
    }
}
"#;
        let analysis = analyze_rust_file(content, "src/s.rs".to_string(), &[]);
        assert!(
            analysis.event_emits.iter().all(|e| e.name != "ready"),
            "emit_status(\"ready\") must not fabricate a Tauri event, got: {:?}",
            analysis.event_emits
        );
    }
    #[test]
    fn event_regex_source_is_not_runtime_calls() {
        let analysis =
            analyze_rust_file(include_str!("../regexes.rs"), "src/regexes.rs".into(), &[]);
        assert!(
            analysis.event_emits.is_empty(),
            "{:?}",
            analysis.event_emits
        );
        assert!(
            analysis.event_listens.is_empty(),
            "{:?}",
            analysis.event_listens
        );
        let content = r###"// app.emit("comment", ());
const PATTERN: &str = r#".listen("raw-noise", |_| {})"#;
#[cfg(test)]
mod tests {
    fn fake() { app.emit("test-noise", ()); }
}
fn real(app: tauri::AppHandle) {
    let s = "zażółć \" .emit(\"string-noise\", ())";
    app.emit("ready", ());
    app.listen("ready", |_| {});
}
"###;
        let analysis = analyze_rust_file(content, "src/events.rs".into(), &[]);
        assert_eq!(analysis.event_emits.len(), 1, "{:?}", analysis.event_emits);
        assert_eq!(
            analysis.event_listens.len(),
            1,
            "{:?}",
            analysis.event_listens
        );
        assert_eq!(analysis.event_emits[0].name, "ready");
        assert_eq!(analysis.event_emits[0].line, 9);
        assert_eq!(analysis.event_listens[0].line, 10);
    }

    #[test]
    fn parse_quote_templates_do_not_emit_false_rust_exports() {
        let content = r#"
use syn::parse_quote;

fn spec() {
    let _expected = parse_quote!(
        pub async fn paste_text_from_overlay(&self) {}
    );
}

pub fn check_file() {}
"#;
        let analysis = analyze_rust_file(content, "tools/ast.rs".into(), &[]);
        let export_names: Vec<(&str, Option<usize>)> = analysis
            .exports
            .iter()
            .map(|e| (e.name.as_str(), e.line))
            .collect();
        assert_eq!(export_names, vec![("check_file", Some(10))]);
    }

    #[test]
    fn emit_to_takes_the_event_from_its_second_argument() {
        // Tauri's `emit_to(target, event, payload)` names the receiving
        // window first. The event is the second argument; reading the first
        // one invented a ghost event called "main" and left the real event's
        // listeners looking orphaned.
        let content = r#"
const PORTAL_CHANGED_EVENT: &str = "demo-portal-changed";
fn notify(handle: &tauri::AppHandle, id: &str) {
    let _ = handle.emit_to("main", "phone-call-saved", serde_json::json!({ "id": id }));
    let _ = handle.emit_to("main", PORTAL_CHANGED_EVENT, ());
    let _ = handle.emit_to(EventTarget::webview_window("main"), "window-targeted", (1, 2));
    let _ = handle.emit("plain-event", ());
}
"#;
        let analysis = analyze_rust_file(content, "src/lib.rs".to_string(), &[]);
        let names: Vec<&str> = analysis
            .event_emits
            .iter()
            .map(|e| e.name.as_str())
            .collect();
        assert_eq!(
            names,
            vec![
                "phone-call-saved",
                "demo-portal-changed",
                "window-targeted",
                "plain-event"
            ],
            "emit_to must report its event argument, never the window target: {:?}",
            analysis.event_emits
        );
        let first = &analysis.event_emits[0];
        assert_eq!(
            first.payload.as_deref(),
            Some(r#"serde_json::json!({ "id": id })"#),
            "emit_to payload is the third argument"
        );
        assert_eq!(
            analysis.event_emits[2].payload.as_deref(),
            Some("(1, 2)"),
            "a tuple payload keeps its parentheses"
        );
    }

    #[test]
    fn emit_to_skips_comments_around_the_event_argument() {
        let content = r#"
fn notify(handle: &tauri::AppHandle) {
    let _ = handle.emit_to("main", /* event, chosen */ "phone-call-saved", ());
    let _ = handle.emit_to("main", /* event */ "ready", ());
    let _ = handle.emit_to("main", "/* event */", ());
}
"#;
        let analysis = analyze_rust_file(content, "src/lib.rs".to_string(), &[]);
        let names: Vec<&str> = analysis
            .event_emits
            .iter()
            .map(|e| e.name.as_str())
            .collect();
        assert_eq!(
            names,
            vec!["phone-call-saved", "ready", "/* event */"],
            "comments must not become event names: {:?}",
            analysis.event_emits
        );
    }

    #[test]
    fn emit_to_decodes_raw_string_event_names() {
        let content = r##"
fn notify(handle: &tauri::AppHandle) {
    let _ = handle.emit_to("main", r#"phone-call-saved"#, ());
    let _ = handle.emit_to("main", r"demo-portal-changed", ());
}
"##;
        let analysis = analyze_rust_file(content, "src/lib.rs".to_string(), &[]);
        let names: Vec<&str> = analysis
            .event_emits
            .iter()
            .map(|e| e.name.as_str())
            .collect();
        assert_eq!(
            names,
            vec!["phone-call-saved", "demo-portal-changed"],
            "raw string literals decode to the event name: {:?}",
            analysis.event_emits
        );
        assert!(
            analysis
                .event_emits
                .iter()
                .all(|e| e.kind == "emit_literal"),
            "raw strings are literals, not identifiers: {:?}",
            analysis.event_emits
        );
    }

    #[test]
    fn emit_to_keeps_char_literals_and_raw_string_payloads() {
        let content = r##"
fn notify(handle: &tauri::AppHandle) {
    let _ = handle.emit_to("main", "ready", '(');
    let _ = handle.emit_to("main", "saved", r#"say "hi""#);
}
"##;
        let analysis = analyze_rust_file(content, "src/lib.rs".to_string(), &[]);
        let names: Vec<&str> = analysis
            .event_emits
            .iter()
            .map(|e| e.name.as_str())
            .collect();
        assert_eq!(
            names,
            vec!["ready", "saved"],
            "char and raw-string payloads must not drop the emitter: {:?}",
            analysis.event_emits
        );
        assert_eq!(
            analysis.event_emits[0].payload.as_deref(),
            Some("'('"),
            "the character literal is the payload"
        );
        assert_eq!(
            analysis.event_emits[1].payload.as_deref(),
            Some(r##"r#"say "hi""#"##),
            "the raw-string payload keeps its embedded quote"
        );
    }

    #[test]
    fn emit_to_resolves_concat_literals_and_rejects_open_expressions() {
        let content = r#"
fn notify(handle: &tauri::AppHandle, suffix: &str) {
    let _ = handle.emit_to("main", concat!(/* event, chosen */ "phone-", "call-saved"), ());
    let _ = handle.emit_to("main", concat!("phone-", suffix), ());
}
"#;
        let analysis = analyze_rust_file(content, "src/lib.rs".to_string(), &[]);
        let names: Vec<&str> = analysis
            .event_emits
            .iter()
            .map(|e| e.name.as_str())
            .collect();
        assert_eq!(
            names,
            vec!["phone-call-saved"],
            "a static concat! is the event; an open concat! is not an identifier: {:?}",
            analysis.event_emits
        );
        assert_eq!(analysis.event_emits[0].kind, "emit_literal");
    }

    #[test]
    fn emit_to_rejects_concat_env_markers() {
        let content = r#"
fn notify(handle: &tauri::AppHandle) {
    let _ = handle.emit_to("main", concat!(env!("CARGO_MANIFEST_DIR"), "/ready"), ());
    let _ = handle.emit_to("main", concat!("phone-", "call-saved"), ());
}
"#;
        let analysis = analyze_rust_file(content, "src/lib.rs".to_string(), &[]);
        let names: Vec<&str> = analysis
            .event_emits
            .iter()
            .map(|e| e.name.as_str())
            .collect();
        assert_eq!(
            names,
            vec!["phone-call-saved"],
            "an env! marker must not become an emitter: {:?}",
            analysis.event_emits
        );
    }

    #[test]
    fn split_call_args_rounds_the_window_to_a_char_boundary() {
        let call = r#"("main", "ready", ())"#;
        let mut rest = String::from(call);
        while rest.len() < 8 * 1024 - 1 {
            rest.push(' ');
        }
        assert_eq!(rest.len(), 8191);
        rest.push('é');
        rest.push_str(" tail");
        assert!(
            !rest.is_char_boundary(8 * 1024),
            "the regression must actually cross a multibyte character"
        );
        let src = format!("f{rest}");
        let open = src.find('(').expect("call");
        let args = split_call_args(&src, open).expect("closed call must parse");
        assert_eq!(args.get(1).map(String::as_str), Some("\"ready\""));
    }

    #[test]
    fn emit_to_ignores_a_trailing_comma() {
        let content = r#"
fn notify(handle: &tauri::AppHandle, payload: Payload) {
    let _ = handle.emit_to("main", "phone-call-saved", payload,);
}
"#;
        let analysis = analyze_rust_file(content, "src/lib.rs".to_string(), &[]);
        assert_eq!(analysis.event_emits.len(), 1, "{:?}", analysis.event_emits);
        assert_eq!(analysis.event_emits[0].name, "phone-call-saved");
        assert_eq!(
            analysis.event_emits[0].payload.as_deref(),
            Some("payload"),
            "a trailing comma must not become part of the payload: {:?}",
            analysis.event_emits[0].payload
        );
    }

    #[test]
    fn emit_to_does_not_split_turbofish_commas() {
        let content = r#"
fn notify(handle: &tauri::AppHandle) {
    let _ = handle.emit_to(target::<u8, u16>(), "ready", ());
    let _ = handle.emit_to(target::<Vec<u8, u16>, u32>(), "nested", ());
    let _ = handle.emit_to(a < b, "saved", ());
}
"#;
        let analysis = analyze_rust_file(content, "src/lib.rs".to_string(), &[]);
        let names: Vec<&str> = analysis
            .event_emits
            .iter()
            .map(|e| e.name.as_str())
            .collect();
        assert_eq!(
            names,
            vec!["ready", "nested", "saved"],
            "turbofish commas must not become the event name: {:?}",
            analysis.event_emits
        );
    }
}
