//! Grammar registry for the eight languages this crate can query.
//!
//! JavaScript, TypeScript, TSX, and Python come from `loctree-ast`. Rust,
//! Swift, Objective-C, C, and C++ come from the grammars already linked on
//! `loctree-rs`. No new crate and no Cargo.toml edit.

use loctree_ast::{Language, Parsers};

/// Canonical language ids, in registry order.
pub const SUPPORTED_LANGUAGES: [&str; 9] = [
    "javascript",
    "typescript",
    "tsx",
    "python",
    "rust",
    "swift",
    "objc",
    "c",
    "cpp",
];

/// Map an alias (`js`, `rs`, `py`, …) onto a canonical id.
pub fn canonical_language(raw: &str) -> Option<&'static str> {
    let key = raw.trim().to_ascii_lowercase();
    let key = key.strip_prefix(".").unwrap_or(&key);
    Some(match key {
        "javascript" | "js" | "jsx" | "mjs" | "cjs" | "node" => "javascript",
        "typescript" | "ts" | "mts" | "cts" => "typescript",
        "tsx" => "tsx",
        "python" | "py" | "pyi" | "pyw" => "python",
        "rust" | "rs" => "rust",
        "swift" => "swift",
        "objc" | "objective-c" | "objectivec" | "obj-c" | "m" | "mm" => "objc",
        "c" | "h" => "c",
        "cpp" | "c++" | "cc" | "cxx" | "hpp" | "hh" | "hxx" => "cpp",
        _ => return None,
    })
}

/// Compiled grammar for a canonical id.
pub fn language_for_id(id: &str) -> Option<Language> {
    let id = canonical_language(id)?;
    match id {
        "javascript" | "typescript" | "tsx" | "python" => Parsers::new_default()
            .lookup(id)
            .map(|parser| parser.language()),
        "rust" => Some(tree_sitter_rust::LANGUAGE.into()),
        "swift" => Some(tree_sitter_swift::LANGUAGE.into()),
        "objc" => Some(tree_sitter_objc::LANGUAGE.into()),
        "c" => Some(tree_sitter_c::LANGUAGE.into()),
        "cpp" => Some(tree_sitter_cpp::LANGUAGE.into()),
        _ => None,
    }
}

/// Language id for a snapshot-relative path, using `file_language` when the
/// extension is ambiguous (a `.h` header).
pub fn language_for_path(path: &str, file_language: &str) -> Option<&'static str> {
    let ext = path
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(path)
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .unwrap_or_default();
    if ext == "h" {
        let hinted = file_language.to_ascii_lowercase();
        if hinted.contains("objc") || hinted.contains("objective") {
            return Some("objc");
        }
        if hinted.contains("c++") || hinted.contains("cpp") {
            return Some("cpp");
        }
        return Some("c");
    }
    if ext == "m" || ext == "mm" {
        return Some("objc");
    }
    canonical_language(&ext).or_else(|| canonical_language(file_language))
}

/// True when `raw` names Zig (`.zig` or `.zon`).
///
/// NOTE FOR W2 INTEGRATOR: `loctree-rs/Cargo.toml` currently does not link
/// `tree-sitter-zig`. Structural Zig extraction is handled in `analyzer/zig.rs`.
/// Once `tree-sitter-zig` is added to `Cargo.toml` (see `SEAM_REQUEST`), add
/// `"zig"` to `SUPPORTED_LANGUAGES`, `canonical_language`, and `language_for_id`.
pub fn is_zig_language_alias(raw: &str) -> bool {
    let key = raw.trim().to_ascii_lowercase();
    matches!(key.strip_prefix('.').unwrap_or(&key), "zig" | "zon")
}

/// True when `path` points to a `.zig` or `.zon` file.
pub fn is_zig_path(path: &str) -> bool {
    path.rsplit(['/', '\\'])
        .next()
        .and_then(|name| name.rsplit_once('.'))
        .is_some_and(|(_, ext)| is_zig_language_alias(ext))
}
