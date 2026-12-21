//! Structural Zig (.zig/.zon) analyzer.
//!
//! Comment- and string-aware lexer/parser extracting:
//! - `@import("...")` references (both `std`/`builtin`/`root` stdlib and local `.zig`/`.zon` edges)
//! - `pub fn`, `fn`, `export fn` / `extern fn` (C-ABI FFI), `pub inline fn`
//! - `struct`, `enum`, `union`, `error` set types, `const`, `var`, and methods inside containers
//! - `test "..." { ... }` blocks
//! - Identifier usage occurrences (`symbol_usages`, `symbol_usage_names`, `local_uses`)
//!   for `scan`, `body`, `slice`, `impact`, and `dead`.
//!
//! Upgrade path: if the Integrator enables a `tree-sitter-zig` crate in `Cargo.toml`
//! (see `ast_query/languages.rs`), this module can delegate AST walking directly to
//! tree-sitter while preserving the exact `FileAnalysis` outputs below.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use once_cell::sync::Lazy;
use regex::Regex;

use crate::types::{
    ExportSymbol, FileAnalysis, ImportEntry, ImportKind, ImportResolutionKind, LocalSymbol,
    SymbolUsage,
};

static RE_IMPORT: Lazy<Regex> =
    Lazy::new(|| Regex::new(r#"@import\(\s*"([^"]+)"\s*\)"#).expect("valid zig import regex"));

static RE_FN_DECL: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r#"^(pub\s+)?(?:(inline|export|threadlocal)\s+)?(?:(extern)(?:\s+"[^"]+")?\s+)?(?:(inline|export)\s+)?fn\s+([A-Za-z_][A-Za-z0-9_]*)\b"#,
    )
    .expect("valid zig fn decl regex")
});

static RE_VAR_DECL: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r#"^(pub\s+)?(?:(extern)(?:\s+"[^"]+")?\s+)?(?:(export|threadlocal|comptime)\s+)?(const|var)\s+([A-Za-z_][A-Za-z0-9_]*)\b(?:\s*:\s*[^=]+)?(?:\s*=\s*(.+))?"#,
    )
    .expect("valid zig var decl regex")
});

static RE_TEST_DECL: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r#"^test(?:\s+(?:"([^"]*)"|([A-Za-z_][A-Za-z0-9_]*)))?\s*\{"#)
        .expect("valid zig test decl regex")
});

/// Analyze a Zig source file (`.zig` or `.zon` manifest).
pub fn analyze_zig_file(content: &str, relative: String) -> FileAnalysis {
    let is_zon = relative.ends_with(".zon");
    let mut analysis = FileAnalysis::new(relative);
    analysis.language = "zig".to_string();

    if is_zon {
        analysis.imports = parse_imports(content);
        return analysis;
    }

    let masked_comments_only = mask_zig_source(content, false);
    let masked_all = mask_zig_source(content, true);

    analysis.imports = parse_imports(&masked_comments_only);

    let mut decl_name_positions: HashSet<(usize, String)> = HashSet::new();
    let mut defined_names: HashSet<String> = HashSet::new();
    let mut container_stack: Vec<(usize, String)> = Vec::new();
    let mut brace_depth: usize = 0;
    let mut test_idx: usize = 0;

    let raw_lines: Vec<&str> = content.lines().collect();
    for (idx, line) in masked_all.lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = line.trim();

        while let Some((open_depth, _)) = container_stack.last() {
            if brace_depth < *open_depth {
                container_stack.pop();
            } else {
                break;
            }
        }

        if !trimmed.is_empty() {
            if let Some(caps) = RE_FN_DECL.captures(trimmed) {
                let is_pub = caps.get(1).is_some();
                let mod_a = caps.get(2).map(|m| m.as_str());
                let is_extern = caps.get(3).is_some();
                let mod_b = caps.get(4).map(|m| m.as_str());
                let is_export = mod_a == Some("export") || mod_b == Some("export");
                if let Some(name_m) = caps.get(5) {
                    let name = name_m.as_str().to_string();
                    decl_name_positions.insert((line_no, name.clone()));
                    defined_names.insert(name.clone());

                    let container = container_stack.last().map(|(_, n)| n.as_str());
                    let is_top_level = brace_depth == 0 || container.is_some();
                    if is_top_level && (is_pub || is_export) && container.is_none() {
                        push_unique_export(
                            &mut analysis.exports,
                            name.clone(),
                            "function",
                            line_no,
                        );
                    }

                    let local_kind = if is_export {
                        "export_fn"
                    } else if is_extern {
                        "extern_fn"
                    } else if container.is_some() {
                        "method"
                    } else {
                        "function"
                    };

                    if is_export || name == "main" {
                        push_unique_string(&mut analysis.entry_points, name.clone());
                    }

                    let raw_sig = raw_lines.get(idx).copied().unwrap_or(trimmed).trim();
                    let context = match container {
                        Some(owner) => format!("{owner}::{raw_sig}"),
                        None => raw_sig.to_string(),
                    };
                    analysis.local_symbols.push(LocalSymbol {
                        name,
                        kind: local_kind.to_string(),
                        line: Some(line_no),
                        context,
                        is_exported: is_pub || is_export,
                    });
                }
            } else if brace_depth == 0
                && let Some(caps) =
                    RE_TEST_DECL.captures(raw_lines.get(idx).copied().unwrap_or(trimmed).trim())
            {
                let test_label = caps
                    .get(1)
                    .or_else(|| caps.get(2))
                    .map(|m| m.as_str())
                    .unwrap_or("anonymous");
                let synthetic = format!("test#{test_idx}");
                test_idx += 1;
                analysis.exports.push(ExportSymbol::new(
                    synthetic.clone(),
                    "test",
                    "named",
                    Some(line_no),
                ));
                analysis.local_symbols.push(LocalSymbol {
                    name: format!("test:{test_label}"),
                    kind: "test".to_string(),
                    line: Some(line_no),
                    context: trimmed.to_string(),
                    is_exported: true,
                });
            } else if let Some(caps) = RE_VAR_DECL.captures(trimmed) {
                let is_pub = caps.get(1).is_some();
                let is_extern = caps.get(2).is_some();
                let is_export = caps.get(3).is_some_and(|m| m.as_str() == "export");
                let decl_kw = caps.get(4).map(|m| m.as_str()).unwrap_or("const");
                let rhs = caps.get(6).map(|m| m.as_str().trim()).unwrap_or("");
                if let Some(name_m) = caps.get(5) {
                    let name = name_m.as_str().to_string();
                    decl_name_positions.insert((line_no, name.clone()));
                    defined_names.insert(name.clone());

                    let container_kind = detect_zig_container_kind(rhs);
                    if brace_depth == 0 && (is_pub || is_export) {
                        let export_kind = match decl_kw {
                            "var" => "var",
                            _ => "const",
                        };
                        push_unique_export(
                            &mut analysis.exports,
                            name.clone(),
                            export_kind,
                            line_no,
                        );
                    }

                    let local_kind = if is_extern {
                        "extern_var"
                    } else if let Some(ck) = container_kind {
                        ck
                    } else {
                        decl_kw
                    };

                    if brace_depth == 0 {
                        let raw_ctx = raw_lines.get(idx).copied().unwrap_or(trimmed).trim();
                        analysis.local_symbols.push(LocalSymbol {
                            name: name.clone(),
                            kind: local_kind.to_string(),
                            line: Some(line_no),
                            context: raw_ctx.to_string(),
                            is_exported: is_pub || is_export,
                        });
                    }

                    if matches!(container_kind, Some("struct" | "enum" | "union"))
                        && trimmed.contains('{')
                    {
                        let opens = trimmed.bytes().filter(|&b| b == b'{').count();
                        let closes = trimmed.bytes().filter(|&b| b == b'}').count();
                        if opens > closes {
                            container_stack.push((brace_depth + 1, name));
                        }
                    }
                }
            }
        }

        let opens = line.bytes().filter(|&b| b == b'{').count();
        let closes = line.bytes().filter(|&b| b == b'}').count();
        brace_depth = brace_depth.saturating_add(opens).saturating_sub(closes);
    }

    collect_zig_usages(
        &masked_all,
        &decl_name_positions,
        &defined_names,
        &mut analysis,
    );

    analysis
}

fn push_unique_export(exports: &mut Vec<ExportSymbol>, name: String, kind: &str, line: usize) {
    if !exports.iter().any(|e| e.name == name && e.kind == kind) {
        exports.push(ExportSymbol::new(name, kind, "named", Some(line)));
    }
}

fn push_unique_string(target: &mut Vec<String>, value: String) {
    if !target.iter().any(|item| item == &value) {
        target.push(value);
    }
}

fn detect_zig_container_kind(rhs: &str) -> Option<&'static str> {
    let head = rhs.trim_start();
    if head.starts_with("struct")
        || head.starts_with("packed struct")
        || head.starts_with("extern struct")
    {
        Some("struct")
    } else if head.starts_with("enum")
        || head.starts_with("packed enum")
        || head.starts_with("extern enum")
    {
        Some("enum")
    } else if head.starts_with("union")
        || head.starts_with("packed union")
        || head.starts_with("extern union")
    {
        Some("union")
    } else if head.starts_with("error") {
        Some("error_set")
    } else {
        None
    }
}

/// Mask Zig comments (`//`, `///`, `//!`), multiline strings (`\\`), and optionally
/// single-line string/char literals while preserving newlines and byte structure.
fn mask_zig_source(content: &str, mask_strings: bool) -> String {
    let mut out = String::with_capacity(content.len());
    for line in content.split_inclusive('\n') {
        let has_nl = line.ends_with('\n');
        let body = if has_nl {
            &line[..line.len() - 1]
        } else {
            line
        };
        let trimmed = body.trim_start();
        if trimmed.starts_with(r"\\") {
            if mask_strings {
                out.extend(std::iter::repeat_n(' ', body.len()));
            } else {
                out.push_str(body);
            }
        } else {
            let bytes = body.as_bytes();
            let mut idx = 0usize;
            let mut in_str = false;
            let mut in_char = false;
            while idx < bytes.len() {
                if !in_str
                    && !in_char
                    && idx + 1 < bytes.len()
                    && bytes[idx] == b'/'
                    && bytes[idx + 1] == b'/'
                {
                    out.extend(std::iter::repeat_n(' ', bytes.len() - idx));
                    break;
                }
                let ch = body[idx..].chars().next().unwrap_or(' ');
                let clen = ch.len_utf8();
                if in_str {
                    if ch == '\\' && idx + 1 < bytes.len() {
                        let next_ch = body[idx + 1..].chars().next().unwrap_or(' ');
                        let next_len = next_ch.len_utf8();
                        if mask_strings {
                            out.push_str("  ");
                        } else {
                            out.push('\\');
                            out.push(next_ch);
                        }
                        idx += 1 + next_len;
                        continue;
                    }
                    if ch == '"' {
                        in_str = false;
                        out.push('"');
                    } else if mask_strings {
                        out.push(' ');
                    } else {
                        out.push(ch);
                    }
                } else if in_char {
                    if ch == '\\' && idx + 1 < bytes.len() {
                        let next_ch = body[idx + 1..].chars().next().unwrap_or(' ');
                        let next_len = next_ch.len_utf8();
                        if mask_strings {
                            out.push_str("  ");
                        } else {
                            out.push('\\');
                            out.push(next_ch);
                        }
                        idx += 1 + next_len;
                        continue;
                    }
                    if ch == '\'' {
                        in_char = false;
                        out.push('\'');
                    } else if mask_strings {
                        out.push(' ');
                    } else {
                        out.push(ch);
                    }
                } else if ch == '"' {
                    in_str = true;
                    out.push('"');
                } else if ch == '\'' {
                    in_char = true;
                    out.push('\'');
                } else {
                    out.push(ch);
                }
                idx += clen;
            }
        }
        if has_nl {
            out.push('\n');
        }
    }
    out
}

fn collect_zig_usages(
    masked_all: &str,
    decl_name_positions: &HashSet<(usize, String)>,
    defined_names: &HashSet<String>,
    analysis: &mut FileAnalysis,
) {
    let mut local_use_seen = HashSet::new();
    for (idx, line) in masked_all.lines().enumerate() {
        let line_no = idx + 1;
        let bytes = line.as_bytes();
        let mut pos = 0usize;
        while pos < bytes.len() {
            let b = bytes[pos];
            if b == b'@' {
                // Skip Zig builtins like @import, @as, @intCast
                pos += 1;
                while pos < bytes.len()
                    && (bytes[pos].is_ascii_alphanumeric() || bytes[pos] == b'_')
                {
                    pos += 1;
                }
                continue;
            }
            if b.is_ascii_alphabetic() || b == b'_' {
                let start = pos;
                pos += 1;
                while pos < bytes.len()
                    && (bytes[pos].is_ascii_alphanumeric() || bytes[pos] == b'_')
                {
                    pos += 1;
                }
                let ident = &line[start..pos];
                if ident.len() < 2 || is_zig_keyword_or_primitive(ident) {
                    continue;
                }
                if decl_name_positions.contains(&(line_no, ident.to_string())) {
                    // Only suppress the declaration site itself; allow subsequent uses on the same line
                    let before = line[..start].trim_end();
                    if before.ends_with("fn")
                        || before.ends_with("const")
                        || before.ends_with("var")
                    {
                        continue;
                    }
                }
                let is_call = bytes.get(pos) == Some(&b'(');
                if is_call
                    || defined_names.contains(ident)
                    || ident.chars().next().is_some_and(|c| c.is_ascii_uppercase())
                {
                    analysis.symbol_usage_names.insert(ident.to_string());
                    if local_use_seen.insert(ident.to_string()) {
                        analysis.local_uses.push(ident.to_string());
                    }
                    if analysis.symbol_usages.len() < 1500 {
                        let snippet = line.trim();
                        let context = if snippet.len() > 120 {
                            snippet[..120].to_string()
                        } else {
                            snippet.to_string()
                        };
                        analysis.symbol_usages.push(SymbolUsage {
                            name: ident.to_string(),
                            line: line_no,
                            context,
                        });
                    }
                }
                continue;
            }
            pos += 1;
        }
    }
}

fn is_zig_keyword_or_primitive(ident: &str) -> bool {
    if matches!(
        ident,
        "addrspace"
            | "align"
            | "allowzero"
            | "and"
            | "anyerror"
            | "anyframe"
            | "anyopaque"
            | "anytype"
            | "asm"
            | "async"
            | "await"
            | "bool"
            | "break"
            | "c_char"
            | "c_int"
            | "c_long"
            | "c_longdouble"
            | "c_longlong"
            | "c_short"
            | "c_uint"
            | "c_ulong"
            | "c_ulonglong"
            | "c_ushort"
            | "callconv"
            | "catch"
            | "comptime"
            | "comptime_float"
            | "comptime_int"
            | "const"
            | "continue"
            | "defer"
            | "else"
            | "enum"
            | "errdefer"
            | "error"
            | "export"
            | "extern"
            | "false"
            | "fn"
            | "for"
            | "if"
            | "inline"
            | "isize"
            | "linksection"
            | "noalias"
            | "noinline"
            | "noreturn"
            | "nosuspend"
            | "null"
            | "opaque"
            | "or"
            | "orelse"
            | "packed"
            | "pub"
            | "resume"
            | "return"
            | "self"
            | "struct"
            | "suspend"
            | "switch"
            | "test"
            | "threadlocal"
            | "true"
            | "try"
            | "type"
            | "undefined"
            | "union"
            | "unreachable"
            | "usingnamespace"
            | "usize"
            | "var"
            | "void"
            | "volatile"
            | "while"
    ) {
        return true;
    }
    let bytes = ident.as_bytes();
    matches!(bytes.first(), Some(b'u' | b'i' | b'f'))
        && bytes.len() >= 2
        && bytes.len() <= 4
        && bytes[1..].iter().all(|b| b.is_ascii_digit())
}

fn parse_imports(masked_content: &str) -> Vec<ImportEntry> {
    let mut imports: Vec<ImportEntry> = Vec::new();
    for (idx, line) in masked_content.lines().enumerate() {
        for caps in RE_IMPORT.captures_iter(line) {
            if let Some(m) = caps.get(1) {
                let path = m.as_str().trim();
                if path.is_empty() {
                    continue;
                }
                if imports.iter().any(|i| i.source == path) {
                    continue;
                }
                let mut entry = ImportEntry::new(path.to_string(), ImportKind::Static);
                entry.line = Some(idx + 1);
                entry.resolution =
                    if path == "std" || path == "builtin" || path == "root" || path == "@import" {
                        ImportResolutionKind::Stdlib
                    } else {
                        ImportResolutionKind::Unknown
                    };
                imports.push(entry);
            }
        }
    }
    imports
}

/// Resolve a Zig `@import("path.zig")` relative to the file's directory.
/// `std`/`builtin`/`root` return None (stdlib).
///
/// G6: every other resolver in this analyzer (JS/TS, Python, Rust) returns a
/// path relative to `root` so impact/cycles can do exact keyed lookups
/// against `FileAnalysis::path` (also root-relative). This resolver used to
/// return the OS-canonical *absolute* path instead, so a resolved Zig edge's
/// `to` never matched any indexed file's `path` and the edge was invisible
/// to impact/cycles. Canonicalize for the `.exists()` check (symlinks,
/// `..`), then re-express the result relative to `root` before returning.
pub fn resolve_zig_import(spec: &str, file_path: &Path, root: &Path) -> Option<String> {
    if spec == "std" || spec == "builtin" || spec == "root" {
        return None;
    }
    let parent = file_path.parent()?;
    let candidate: PathBuf = if Path::new(spec).is_absolute() {
        PathBuf::from(spec)
    } else {
        parent.join(spec)
    };
    if candidate.exists() {
        let canon = candidate.canonicalize().unwrap_or(candidate);
        let canon_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        // Indexed FileAnalysis paths are slash-normalized; keep edge targets
        // in the same alphabet on Windows.
        let rel = canon
            .strip_prefix(&canon_root)
            .ok()?
            .to_string_lossy()
            .replace('\\', "/");
        return Some(rel);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pub_decls() {
        let src = r#"
const std = @import("std");

pub fn main() void {
    _ = std;
}

pub const VERSION = "1.0";
pub var global_counter: u32 = 0;
pub inline fn fast() u32 { return 1; }
pub extern fn c_api() c_int;

fn private_helper() void {}
"#;
        let analysis = analyze_zig_file(src, "main.zig".to_string());
        let fns: Vec<_> = analysis
            .exports
            .iter()
            .filter(|e| e.kind == "function")
            .map(|e| e.name.clone())
            .collect();
        assert!(fns.contains(&"main".to_string()));
        assert!(fns.contains(&"fast".to_string()));
        assert!(fns.contains(&"c_api".to_string()));
        assert!(!fns.contains(&"private_helper".to_string()));

        let consts: Vec<_> = analysis
            .exports
            .iter()
            .filter(|e| e.kind == "const")
            .map(|e| e.name.clone())
            .collect();
        assert!(consts.contains(&"VERSION".to_string()));

        let vars: Vec<_> = analysis
            .exports
            .iter()
            .filter(|e| e.kind == "var")
            .map(|e| e.name.clone())
            .collect();
        assert!(vars.contains(&"global_counter".to_string()));
    }

    #[test]
    fn parses_imports() {
        let src = r#"
const std = @import("std");
const mem = @import("std.mem");
const local = @import("./helpers.zig");
const tree = @import("../shared/tree.zig");
// Commented:  const skip = @import("skip.zig");
"#;
        let analysis = analyze_zig_file(src, "main.zig".to_string());
        let imports: Vec<_> = analysis.imports.iter().map(|i| i.source.clone()).collect();
        assert!(imports.contains(&"std".to_string()));
        assert!(imports.contains(&"std.mem".to_string()));
        assert!(imports.contains(&"./helpers.zig".to_string()));
        assert!(imports.contains(&"../shared/tree.zig".to_string()));
        assert!(!imports.contains(&"skip.zig".to_string()));
    }

    #[test]
    fn std_import_marked_stdlib() {
        let src = r#"const std = @import("std");"#;
        let analysis = analyze_zig_file(src, "main.zig".to_string());
        let std_entry = analysis
            .imports
            .iter()
            .find(|i| i.source == "std")
            .expect("std import present");
        assert_eq!(std_entry.resolution, ImportResolutionKind::Stdlib);
    }

    #[test]
    fn resolve_zig_import_returns_root_relative_path() {
        // G6: resolve_zig_import used to return the OS-canonical *absolute*
        // path while every other resolver (JS/TS, Python, Rust) returns a
        // path relative to `root` — impact/cycles key their lookups against
        // `FileAnalysis::path`, which is always root-relative, so an absolute
        // `to` made every Zig edge invisible to those passes.
        let tmp = tempfile::TempDir::new().expect("temp dir");
        let root = tmp.path();
        std::fs::create_dir_all(root.join("src")).expect("mkdir src");
        std::fs::write(root.join("src/main.zig"), "// entry\n").expect("write main.zig");
        std::fs::write(root.join("src/helpers.zig"), "pub fn help() void {}\n")
            .expect("write helpers.zig");

        let file_path = root.join("src/main.zig");
        let resolved =
            resolve_zig_import("./helpers.zig", &file_path, root).expect("resolves sibling");

        assert!(
            !resolved.starts_with('/'),
            "resolved zig import must be root-relative, got: {resolved:?}"
        );
        assert!(
            !Path::new(&resolved).is_absolute(),
            "resolved zig import must not be an absolute path: {resolved:?}"
        );
        assert_eq!(resolved, "src/helpers.zig");
    }

    #[test]
    fn resolve_zig_import_rejects_target_outside_root() {
        let tmp = tempfile::TempDir::new().expect("temp dir");
        let root = tmp.path().join("src");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("main.zig"), "// entry\n").unwrap();
        std::fs::write(tmp.path().join("shared.zig"), "pub fn shared() void {}\n").unwrap();
        assert_eq!(
            resolve_zig_import("../shared.zig", &root.join("main.zig"), &root),
            None,
            "outside-root files cannot be local graph targets"
        );
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(tmp.path().join("shared.zig"), root.join("alias.zig"))
                .unwrap();
            assert_eq!(
                resolve_zig_import("alias.zig", &root.join("main.zig"), &root),
                None,
                "a symlink must not bypass the canonical root fence"
            );
        }
    }

    #[test]
    fn counts_tests() {
        let src = r#"
test "basic math" {
    try std.testing.expect(1 + 1 == 2);
}

test "another test" {
    try std.testing.expect(true);
}

pub fn main() void {}
"#;
        let analysis = analyze_zig_file(src, "main.zig".to_string());
        let tests: Vec<_> = analysis
            .exports
            .iter()
            .filter(|e| e.kind == "test")
            .collect();
        assert_eq!(tests.len(), 2);
    }
}
