//! Source code preprocessing for Rust analysis.
//!
//! Provides functions to strip test code, comments, and function-body imports
//! to avoid false positives in dependency and dead code analysis.

/// Find the position of the closing `]` that balances the opening one.
/// Returns the index of that `]` in the input, or 0 if not found.
pub(super) fn find_balanced_bracket(s: &str) -> usize {
    let mut depth = 0i32;
    for (i, ch) in s.char_indices() {
        match ch {
            '[' => depth += 1,
            ']' => {
                if depth == 0 {
                    return i;
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    0
}

/// Pass-through for function bodies (previously stripped inner `use` stmts).
/// Inner `use crate::...` (even inside fn) ARE real module consumers for impact/slice/
/// who-imports. Stripping them produced false "safe to remove" and invisible importers
/// (see private contributor feedback (not exported):2900, 3144). Local uses still participate in the import graph;
/// cycles pass can tolerate or filter length-1/self if needed.
/// KNOWN-GAP: if future cycle FP appears from this, filter in cycles.rs not by
/// stripping declarations here.
pub(super) fn strip_function_body_uses(content: &str) -> String {
    // Do not strip `use` statements from fn bodies: they establish real consumer
    // edges (e.g. CLI handler `use crate::watch::{...};` inside fn must make the
    // handler a consumer of watch.rs for impact/slice). The previous strip was
    // a local-optimum for "avoid false cycles" that violated the core promise.
    content.to_string()
}

/// External `#[cfg(test)] mod name;` declaration. Inline `mod name { ... }`
/// stays inside the parent file and is not returned. `path` is the `#[path]`
/// written on this declaration, including one that sits between `#[cfg(test)]`
/// and `mod`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CfgTestExternalMod {
    pub(crate) name: String,
    pub(crate) path: Option<String>,
    pub(crate) name_offset: usize,
}

/// Names of external `#[cfg(test)] mod name;` declarations.
pub(crate) fn cfg_test_external_module_names(content: &str) -> Vec<String> {
    cfg_test_external_mod_decls(content)
        .into_iter()
        .map(|decl| decl.name)
        .collect()
}

/// External `#[cfg(test)] mod name;` items, with the path that belongs to
/// each one. `strip_cfg_test_modules` still removes the item from production
/// text so that path cannot attach to the next declaration. This walk reads
/// the original text and keeps the declaration itself.
pub(crate) fn cfg_test_external_mod_decls(content: &str) -> Vec<CfgTestExternalMod> {
    let bytes = content.as_bytes();
    let mut i = 0usize;
    let mut attrs: Vec<String> = Vec::new();
    let mut out = Vec::new();
    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if let Some(next) = skip_comment(content, i) {
            i = next;
            continue;
        }
        if let Some(next) = skip_rust_string(content, i) {
            attrs.clear();
            i = next;
            continue;
        }
        if let Some(next) = skip_char_literal(content, i) {
            attrs.clear();
            i = next;
            continue;
        }
        if let Some(end) = attribute_end(content, i) {
            attrs.push(content[i..end].to_string());
            i = end;
            continue;
        }
        if keyword_at(content, i, "pub") {
            i = skip_visibility(content, i);
            continue;
        }
        if keyword_at(content, i, "mod") {
            let after_kw = skip_ws_and_comments(content, i + 3);
            if let Some((name, name_at, after_name)) = read_ident(content, after_kw) {
                let after_name = skip_ws_and_comments(content, after_name);
                if after_name < bytes.len() && bytes[after_name] == b';' {
                    if attrs.iter().any(|attr| is_cfg_test_attribute(attr)) {
                        let path = attrs.iter().find_map(|attr| attribute_path_value(attr));
                        out.push(CfgTestExternalMod {
                            name,
                            path: path.filter(|value| !value.is_empty()),
                            name_offset: name_at,
                        });
                    }
                    attrs.clear();
                    i = after_name + 1;
                    continue;
                }
            }
            attrs.clear();
            i += 3;
            continue;
        }
        attrs.clear();
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            i += 1;
            while i < bytes.len() && is_ident_byte(bytes[i]) {
                i += 1;
            }
            continue;
        }
        i += 1;
    }
    out
}

fn read_ident(content: &str, i: usize) -> Option<(String, usize, usize)> {
    let bytes = content.as_bytes();
    if i >= bytes.len() || !(bytes[i].is_ascii_alphabetic() || bytes[i] == b'_') {
        return None;
    }
    let mut j = i + 1;
    while j < bytes.len() && is_ident_byte(bytes[j]) {
        j += 1;
    }
    Some((content[i..j].to_string(), i, j))
}

/// Value of `#[path = "..."]`. Same shape as the declaration scanner: a
/// `path` identifier, then `=`, then a plain string. No look-around.
fn attribute_path_value(attr: &str) -> Option<String> {
    let bytes = attr.as_bytes();
    let mut i = 0usize;
    while i + 4 <= bytes.len() {
        let boundary_ok = i == 0 || !is_ident_byte(bytes[i - 1]);
        if boundary_ok
            && &bytes[i..i + 4] == b"path"
            && (i + 4 == bytes.len() || !is_ident_byte(bytes[i + 4]))
        {
            let mut j = i + 4;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'=' {
                j += 1;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == b'"' {
                    j += 1;
                    let start = j;
                    while j < bytes.len() && bytes[j] != b'"' && bytes[j] != b'\\' {
                        j += 1;
                    }
                    if j < bytes.len() && bytes[j] == b'"' {
                        return Some(attr[start..j].to_string());
                    }
                }
            }
        }
        i += 1;
    }
    None
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn keyword_at(content: &str, i: usize, keyword: &str) -> bool {
    let bytes = content.as_bytes();
    let kw = keyword.as_bytes();
    if i + kw.len() > bytes.len() || &bytes[i..i + kw.len()] != kw {
        return false;
    }
    if i > 0 && is_ident_byte(bytes[i - 1]) {
        return false;
    }
    let after = i + kw.len();
    after == bytes.len() || !is_ident_byte(bytes[after])
}

/// `//` and `///` stop before the newline. Block comments nest.
fn skip_comment(content: &str, i: usize) -> Option<usize> {
    let bytes = content.as_bytes();
    if i + 1 >= bytes.len() || bytes[i] != b'/' {
        return None;
    }
    if bytes[i + 1] == b'/' {
        let mut j = i + 2;
        while j < bytes.len() && bytes[j] != b'\n' {
            j += 1;
        }
        return Some(j);
    }
    if bytes[i + 1] == b'*' {
        let mut j = i + 2;
        let mut depth = 1i32;
        while j + 1 < bytes.len() && depth > 0 {
            if bytes[j] == b'/' && bytes[j + 1] == b'*' {
                depth += 1;
                j += 2;
            } else if bytes[j] == b'*' && bytes[j + 1] == b'/' {
                depth -= 1;
                j += 2;
            } else {
                j += 1;
            }
        }
        return Some(j.min(bytes.len()));
    }
    None
}

/// Skip a string or raw-string literal starting at `i`.
/// An identifier that merely starts with `b` or `r` returns `None`.
fn skip_rust_string(content: &str, i: usize) -> Option<usize> {
    let bytes = content.as_bytes();
    let n = bytes.len();
    if i >= n {
        return None;
    }
    let mut j = i;
    if bytes[j] == b'b' {
        if j + 1 < n && (bytes[j + 1] == b'"' || bytes[j + 1] == b'r') {
            j += 1;
        } else {
            return None;
        }
    }
    if j < n && bytes[j] == b'r' {
        let mut k = j + 1;
        let mut hashes = 0usize;
        while k < n && bytes[k] == b'#' {
            hashes += 1;
            k += 1;
        }
        if k >= n || bytes[k] != b'"' {
            return None;
        }
        k += 1;
        while k < n {
            if bytes[k] == b'"' {
                let mut seen = 0usize;
                while seen < hashes && k + 1 + seen < n && bytes[k + 1 + seen] == b'#' {
                    seen += 1;
                }
                if seen == hashes {
                    return Some(k + 1 + hashes);
                }
            }
            k += 1;
        }
        return Some(n);
    }
    if j < n && bytes[j] == b'"' {
        j += 1;
        while j < n {
            if bytes[j] == b'\\' {
                j += 1;
                if j < n {
                    j += 1;
                }
                continue;
            }
            if bytes[j] == b'"' {
                return Some(j + 1);
            }
            j += 1;
        }
        return Some(n);
    }
    None
}

fn skip_char_literal(content: &str, i: usize) -> Option<usize> {
    let bytes = content.as_bytes();
    if i >= bytes.len() || bytes[i] != b'\'' {
        return None;
    }
    let mut j = i + 1;
    if j >= bytes.len() {
        return None;
    }
    if bytes[j] == b'\\' {
        j += 1;
        if j >= bytes.len() {
            return None;
        }
        if bytes[j] == b'u' && j + 1 < bytes.len() && bytes[j + 1] == b'{' {
            j += 2;
            while j < bytes.len() && bytes[j] != b'}' {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'}' {
                j += 1;
            } else {
                return None;
            }
        } else {
            j += 1;
        }
    } else if bytes[j] == b'\'' {
        return None;
    } else {
        let ch = content[j..].chars().next()?;
        j += ch.len_utf8();
    }
    if j < bytes.len() && bytes[j] == b'\'' {
        Some(j + 1)
    } else {
        None
    }
}

fn skip_ws_and_comments(content: &str, mut i: usize) -> usize {
    let bytes = content.as_bytes();
    loop {
        if i >= bytes.len() {
            return i;
        }
        if bytes[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if let Some(next) = skip_comment(content, i) {
            i = next;
            continue;
        }
        return i;
    }
}

fn attribute_end(content: &str, i: usize) -> Option<usize> {
    let bytes = content.as_bytes();
    if i + 1 >= bytes.len() || bytes[i] != b'#' || bytes[i + 1] != b'[' {
        return None;
    }
    let mut j = i + 2;
    let mut depth = 1i32;
    while j < bytes.len() {
        if let Some(next) = skip_comment(content, j) {
            j = next;
            continue;
        }
        if let Some(next) = skip_rust_string(content, j) {
            j = next;
            continue;
        }
        match bytes[j] {
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                j += 1;
                if depth == 0 {
                    return Some(j);
                }
                continue;
            }
            _ => {}
        }
        j += 1;
    }
    None
}

fn is_cfg_test_attribute(attr: &str) -> bool {
    let attr = attr.trim();
    attr.starts_with("#[cfg(test)") || (attr.starts_with("#[cfg(all(") && attr.contains("test"))
}

fn skip_visibility(content: &str, i: usize) -> usize {
    if !keyword_at(content, i, "pub") {
        return i;
    }
    let bytes = content.as_bytes();
    let mut j = i + 3;
    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
        j += 1;
    }
    if j < bytes.len() && bytes[j] == b'(' {
        let mut depth = 1i32;
        j += 1;
        while j < bytes.len() && depth > 0 {
            match bytes[j] {
                b'(' => depth += 1,
                b')' => depth -= 1,
                _ => {}
            }
            j += 1;
        }
    }
    j
}

fn balanced_brace_end(content: &str, open: usize) -> Option<usize> {
    let bytes = content.as_bytes();
    if open >= bytes.len() || bytes[open] != b'{' {
        return None;
    }
    let mut i = open;
    let mut depth = 0i32;
    while i < bytes.len() {
        if let Some(next) = skip_comment(content, i) {
            i = next;
            continue;
        }
        if let Some(next) = skip_rust_string(content, i) {
            i = next;
            continue;
        }
        if let Some(next) = skip_char_literal(content, i) {
            i = next;
            continue;
        }
        match bytes[i] {
            b'{' => {
                depth += 1;
                i += 1;
            }
            b'}' => {
                depth -= 1;
                i += 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => i += 1,
        }
    }
    None
}

/// Byte index just past a `mod` item that the `#[cfg(test)]` at `from` (the
/// first byte after that attribute) actually decorates. Other attributes, doc
/// comments, and `pub` stay with that item. `None` when the next item is not
/// a module, so only the attribute itself is dropped.
fn cfg_test_module_end(content: &str, from: usize) -> Option<usize> {
    let bytes = content.as_bytes();
    let mut i = from;
    loop {
        i = skip_ws_and_comments(content, i);
        if i >= bytes.len() {
            return None;
        }
        if let Some(end) = attribute_end(content, i) {
            i = end;
            continue;
        }
        break;
    }
    if keyword_at(content, i, "pub") {
        i = skip_visibility(content, i);
        i = skip_ws_and_comments(content, i);
    }
    if i >= bytes.len() || !keyword_at(content, i, "mod") {
        return None;
    }
    i = skip_ws_and_comments(content, i + 3);
    if i >= bytes.len() || !(bytes[i].is_ascii_alphabetic() || bytes[i] == b'_') {
        return None;
    }
    i += 1;
    while i < bytes.len() && is_ident_byte(bytes[i]) {
        i += 1;
    }
    i = skip_ws_and_comments(content, i);
    if i >= bytes.len() {
        return None;
    }
    if bytes[i] == b';' {
        return Some(i + 1);
    }
    if bytes[i] == b'{' {
        return Some(balanced_brace_end(content, i).unwrap_or(bytes.len()));
    }
    None
}

fn push_newlines(out: &mut String, span: &str) {
    for byte in span.bytes() {
        if byte == b'\n' {
            out.push('\n');
        }
    }
}

/// Drop `#[cfg(test)]` modules from production analysis.
///
/// The attribute, a following `#[path]`, a doc comment, and `pub` all belong
/// to that module. Leaving the path attribute in the output makes the next
/// `mod` declaration inherit it. A `#[cfg(test)]` on a non-module drops only
/// the attribute. Newlines in the removed span stay, so later line numbers
/// do not move.
pub(crate) fn strip_cfg_test_modules(content: &str) -> String {
    let mut out = String::with_capacity(content.len());
    let mut i = 0;
    while i < content.len() {
        if let Some(next) = skip_comment(content, i) {
            out.push_str(&content[i..next]);
            i = next;
            continue;
        }
        if let Some(next) = skip_rust_string(content, i) {
            out.push_str(&content[i..next]);
            i = next;
            continue;
        }
        if let Some(end) = attribute_end(content, i) {
            let attr = &content[i..end];
            if is_cfg_test_attribute(attr) {
                if let Some(item_end) = cfg_test_module_end(content, end) {
                    push_newlines(&mut out, &content[i..item_end]);
                    i = item_end;
                    continue;
                }
                push_newlines(&mut out, attr);
                i = end;
                continue;
            }
            out.push_str(attr);
            i = end;
            continue;
        }
        let Some(ch) = content[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Inline `mod name { ... }` frames that enclose `byte_offset`.
///
/// `fn`, `impl`, and other braces do not count. A `use` written directly in a
/// function body is depth 0. Comments, strings, and attributes do not
/// contribute braces.
pub(super) fn inline_mod_depth_at(content: &str, byte_offset: usize) -> usize {
    let end = byte_offset.min(content.len());
    let bytes = content.as_bytes();
    let mut i = 0usize;
    let mut frames: Vec<bool> = Vec::new();
    let mut pending_mod = false;
    while i < end {
        if let Some(next) = skip_comment(content, i) {
            i = next.min(end);
            continue;
        }
        if let Some(next) = skip_rust_string(content, i) {
            i = next.min(end);
            continue;
        }
        if let Some(next) = skip_char_literal(content, i) {
            i = next.min(end);
            continue;
        }
        if let Some(next) = attribute_end(content, i) {
            i = next.min(end);
            continue;
        }
        if keyword_at(content, i, "mod") {
            let mut j = skip_ws_and_comments(content, i + 3);
            if j < bytes.len() && (bytes[j].is_ascii_alphabetic() || bytes[j] == b'_') {
                j += 1;
                while j < bytes.len() && is_ident_byte(bytes[j]) {
                    j += 1;
                }
                j = skip_ws_and_comments(content, j);
                if j < end && bytes.get(j) == Some(&b'{') {
                    pending_mod = true;
                }
            }
            i += 3;
            continue;
        }
        match bytes[i] {
            b'{' => {
                frames.push(pending_mod);
                pending_mod = false;
                i += 1;
            }
            b'}' => {
                frames.pop();
                pending_mod = false;
                i += 1;
            }
            _ => i += 1,
        }
    }
    frames.iter().filter(|is_mod| **is_mod).count()
}

/// Names this file's module scope owns, and names its file-level `super` import brings in.
///
/// `star` is a file-level `use super::*` (one `super` only). `names` are the
/// bindings of a file-level `use super::name` or `use super::{name}`. `owned`
/// are items and modules declared in this file's module scope. A `use` or item
/// inside a function or an inline module is not file-level.
pub(super) struct FileSuperScope {
    star: bool,
    names: Vec<String>,
    owned: Vec<String>,
}

impl FileSuperScope {
    fn brings(&self, name: &str) -> bool {
        self.star || self.names.iter().any(|candidate| candidate == name)
    }

    fn owns(&self, name: &str) -> bool {
        self.owned.iter().any(|candidate| candidate == name)
    }
}

pub(super) fn file_super_scope(content: &str) -> FileSuperScope {
    let bytes = content.as_bytes();
    let mut scope = FileSuperScope {
        star: false,
        names: Vec::new(),
        owned: Vec::new(),
    };
    let mut i = 0usize;
    let mut depth = 0i32;
    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if let Some(next) = skip_comment(content, i) {
            i = next;
            continue;
        }
        if let Some(next) = skip_rust_string(content, i) {
            i = next;
            continue;
        }
        if let Some(next) = skip_char_literal(content, i) {
            i = next;
            continue;
        }
        if let Some(end) = attribute_end(content, i) {
            i = end;
            continue;
        }
        if bytes[i] == b'{' {
            depth += 1;
            i += 1;
            continue;
        }
        if bytes[i] == b'}' {
            depth = depth.saturating_sub(1);
            i += 1;
            continue;
        }
        if depth == 0 {
            let after_vis = skip_visibility(content, i);
            if after_vis != i {
                i = after_vis;
                continue;
            }
            if keyword_at(content, i, "use") {
                let (path, next) = read_until_semicolon(content, i + 3);
                record_file_super_use(&path, &mut scope);
                i = next;
                continue;
            }
            if let Some(name_at) = item_name_after_keyword(content, i)
                && let Some((name, _, end)) = read_ident(content, name_at)
            {
                scope.owned.push(name);
                i = end;
                continue;
            }
        }
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            i += 1;
            while i < bytes.len() && is_ident_byte(bytes[i]) {
                i += 1;
            }
            continue;
        }
        i += 1;
    }
    scope
}

/// Byte index of the item name when `i` is `fn`, `struct`, `mod`, or another
/// module-scope item keyword. `None` when `i` is not one of those keywords.
fn item_name_after_keyword(content: &str, i: usize) -> Option<usize> {
    const KEYWORDS: [&str; 10] = [
        "macro_rules",
        "fn",
        "struct",
        "enum",
        "trait",
        "type",
        "const",
        "static",
        "union",
        "mod",
    ];
    let bytes = content.as_bytes();
    for keyword in KEYWORDS {
        if !keyword_at(content, i, keyword) {
            continue;
        }
        let mut j = i + keyword.len();
        if keyword == "macro_rules" {
            j = skip_ws_and_comments(content, j);
            if j < bytes.len() && bytes[j] == b'!' {
                j += 1;
            }
        }
        return Some(skip_ws_and_comments(content, j));
    }
    None
}

fn read_until_semicolon(content: &str, mut i: usize) -> (String, usize) {
    let start = i;
    let bytes = content.as_bytes();
    while i < bytes.len() {
        if let Some(next) = skip_comment(content, i) {
            i = next;
            continue;
        }
        if let Some(next) = skip_rust_string(content, i) {
            i = next;
            continue;
        }
        if let Some(next) = skip_char_literal(content, i) {
            i = next;
            continue;
        }
        if bytes[i] == b';' {
            return (content[start..i].to_string(), i + 1);
        }
        i += 1;
    }
    (content[start..].to_string(), i)
}

/// File-level `use super::*`, `use super::name`, and `use super::{name}`.
/// A second `super` names the grandparent and is not this file's own glob.
fn record_file_super_use(path: &str, scope: &mut FileSuperScope) {
    let path = path.trim();
    if path.is_empty() {
        return;
    }
    let segments: Vec<&str> = path
        .split("::")
        .map(str::trim)
        .filter(|segment| !segment.is_empty())
        .collect();
    if segments.first().copied() != Some("super") || segments.get(1).copied() == Some("super") {
        return;
    }
    let Some(second) = segments.get(1).copied() else {
        return;
    };
    if segments.len() == 2 && second == "*" {
        scope.star = true;
        return;
    }
    if segments.len() == 2 && !second.starts_with('{') {
        if let Some(binding) = binding_ident(second) {
            scope.names.push(binding);
        }
        return;
    }
    if !second.starts_with('{') {
        return;
    }
    let Some((_, braces)) = super::imports::split_use_prefix_and_braces(path) else {
        return;
    };
    for (full, _original, exported) in super::imports::expand_use_brace_paths("super", braces) {
        let Some(after) = full.strip_prefix("super::") else {
            continue;
        };
        if after.is_empty() || after.contains("::") || after == "*" {
            continue;
        }
        if !exported.is_empty() && exported != "_" {
            scope.names.push(exported);
        }
    }
}

fn binding_ident(segment: &str) -> Option<String> {
    let segment = segment.trim();
    let (path, alias) = segment
        .split_once(" as ")
        .map(|(path, alias)| (path.trim(), Some(alias.trim())))
        .unwrap_or((segment, None));
    if path.contains('{') || path.contains("::") || path == "*" || path == "self" {
        return None;
    }
    let name = alias.unwrap_or(path);
    if name.is_empty() || name == "_" || !is_plain_ident(name) {
        return None;
    }
    Some(name.to_string())
}

fn is_plain_ident(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn leading_ident(path: &str) -> Option<&str> {
    let path = path.trim_start();
    let mut end = 0usize;
    for (idx, ch) in path.char_indices() {
        let ok = if idx == 0 {
            ch.is_ascii_alphabetic() || ch == '_'
        } else {
            ch.is_ascii_alphanumeric() || ch == '_'
        };
        if !ok {
            break;
        }
        end = idx + ch.len_utf8();
    }
    (end > 0).then(|| &path[..end])
}

/// A retreated `self::name::...` whose `name` this file does not declare or
/// define is the file's own `use super::*` or `use super::{name}` binding.
/// Resolve it as `super::name::...` from the file. Without that import the
/// retreated `self::` path stays, and resolution emits nothing.
fn lift_retreated_file_super(path: &str, scope: &FileSuperScope) -> String {
    let Some(rest) = path.strip_prefix("self::") else {
        return path.to_string();
    };
    let rest = rest.trim_start();
    let Some(name) = leading_ident(rest) else {
        return path.to_string();
    };
    if matches!(name, "self" | "super" | "crate") || scope.owns(name) || !scope.brings(name) {
        return path.to_string();
    }
    format!("super::{rest}")
}

/// Drop `depth` leading `super` segments.
///
/// Those segments name the inline modules in this same file. `None` means the
/// path climbs only as far as this file, so it is not an edge to another file.
/// A remainder that names a child of this file is rewritten to `self::...`.
/// A remainder whose first name is neither declared nor defined here, and that
/// the file imports from its parent, is rewritten to `super::...`.
/// Paths that do not start with `super` are unchanged. `depth == 0` returns
/// the path as written.
pub(super) fn retreat_inline_supers(
    path: &str,
    depth: usize,
    scope: &FileSuperScope,
) -> Option<String> {
    if depth == 0 {
        return Some(path.to_string());
    }
    let mut rest = path.trim();
    if !rest.starts_with("super::") && rest != "super" {
        return Some(path.to_string());
    }
    let mut left = depth;
    while left > 0 {
        if let Some(tail) = rest.strip_prefix("super::") {
            rest = tail.trim_start();
            left -= 1;
            continue;
        }
        if rest == "super" {
            return None;
        }
        break;
    }
    if rest.is_empty() || rest == "*" || rest.starts_with('{') {
        return None;
    }
    if rest == "super" || rest.starts_with("super::") {
        return Some(rest.to_string());
    }
    if !rest.contains("::") {
        return None;
    }
    Some(lift_retreated_file_super(&format!("self::{rest}"), scope))
}

/// Strip `#[...]` attributes from a string (handles nested brackets).
pub(super) fn strip_cfg_attributes(s: &str) -> String {
    let mut result = String::new();
    let mut chars = s.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch == '#' {
            // Check if next char is '['
            if chars.peek() == Some(&'[') {
                chars.next(); // consume '['
                let mut depth = 1;
                // Skip until we find the matching ']'
                for inner in chars.by_ref() {
                    match inner {
                        '[' => depth += 1,
                        ']' => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        _ => {}
                    }
                }
                continue;
            }
        }
        result.push(ch);
    }
    result
}

/// Strip both line comments (//) and block comments (/* */) from Rust source code.
/// This prevents false positives where type names are mentioned in comments.
pub(super) fn strip_comments(content: &str) -> String {
    let mut result = String::new();
    let mut chars = content.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch == '/' {
            match chars.peek() {
                Some('/') => {
                    // Line comment - skip until newline
                    chars.next(); // consume second '/'
                    while let Some(&next) = chars.peek() {
                        if next == '\n' {
                            result.push('\n'); // preserve newline for line counting
                            chars.next();
                            break;
                        }
                        chars.next();
                    }
                    continue;
                }
                Some('*') => {
                    // Block comment - skip until */
                    chars.next(); // consume '*'
                    let mut prev_star = false;
                    for next in chars.by_ref() {
                        if prev_star && next == '/' {
                            break;
                        }
                        prev_star = next == '*';
                        // Preserve newlines for line counting
                        if next == '\n' {
                            result.push('\n');
                        }
                    }
                    continue;
                }
                _ => {}
            }
        }
        result.push(ch);
    }
    result
}

/// Replace string and raw-string literal BODIES with spaces, line-preserving.
///
/// Newlines pass through unchanged and every delimiter (the quotes, and a raw
/// string's `r`/`b`/`#` prefix) is kept verbatim — only the content between
/// the opening and closing quote becomes spaces, one space per character, so
/// byte offsets per line stay plausible for downstream line-based tools.
/// Mirrors [`strip_comments`]'s style (structure kept, content blanked).
///
/// Handles:
/// - Regular strings: `"..."`, honoring `\"` / `\\` escapes so an escaped
///   quote never terminates the literal early.
/// - Raw strings: `r"..."` and `r#"..."#` / `r##"..."##` / … — the closing
///   delimiter is `"` followed by exactly as many `#` as the opener.
/// - Byte and raw-byte strings: `b"..."`, `br"..."`, `br#"..."#`, same rules.
/// - Char literals (`'x'`, `'\''`, `'\n'`, `'"'`) are recognized and passed
///   through UNCHANGED — a `"` inside one (`'"'`) must never be mistaken for
///   a string opener. A lifetime (`'a`, `'static`) is not a char literal (no
///   closing `'` follows a single token) and is left untouched either way.
pub(crate) fn strip_string_spans(content: &str) -> String {
    let chars: Vec<char> = content.chars().collect();
    let n = chars.len();
    let mut out = String::with_capacity(content.len());
    let mut i = 0usize;

    while i < n {
        let ch = chars[i];

        // Comments pass through verbatim: a quote inside `//` or `/* */`
        // must never flip the lexer into string state (audit N03). Their
        // content is strip_comments' job downstream, not this pass's.
        if ch == '/' && chars.get(i + 1) == Some(&'/') {
            while i < n && chars[i] != '\n' {
                out.push(chars[i]);
                i += 1;
            }
            continue;
        }
        if ch == '/' && chars.get(i + 1) == Some(&'*') {
            out.push('/');
            out.push('*');
            i += 2;
            // Rust block comments nest.
            let mut depth = 1usize;
            while i < n && depth > 0 {
                if chars[i] == '/' && chars.get(i + 1) == Some(&'*') {
                    depth += 1;
                    out.push('/');
                    out.push('*');
                    i += 2;
                } else if chars[i] == '*' && chars.get(i + 1) == Some(&'/') {
                    depth -= 1;
                    out.push('*');
                    out.push('/');
                    i += 2;
                } else {
                    out.push(chars[i]);
                    i += 1;
                }
            }
            continue;
        }

        // Raw / byte-raw string prefix: optional `b`, then `r`, then zero or
        // more `#`, then the opening `"`. Only consumed when this exact
        // shape is present — an ordinary identifier starting `r`/`b` falls
        // through untouched (no `#`+`"` follows it).
        let mut j = i;
        if chars.get(j) == Some(&'b') {
            j += 1;
        }
        if chars.get(j) == Some(&'r') {
            let mut k = j + 1;
            let mut hashes = 0usize;
            while chars.get(k) == Some(&'#') {
                hashes += 1;
                k += 1;
            }
            if chars.get(k) == Some(&'"') {
                for &c in &chars[i..=k] {
                    out.push(c);
                }
                i = k + 1;
                loop {
                    if i >= n {
                        break;
                    }
                    if chars[i] == '"' {
                        let mut m = i + 1;
                        let mut seen = 0usize;
                        while seen < hashes && chars.get(m) == Some(&'#') {
                            seen += 1;
                            m += 1;
                        }
                        if seen == hashes {
                            out.push('"');
                            for _ in 0..hashes {
                                out.push('#');
                            }
                            i = m;
                            break;
                        }
                    }
                    push_masked_char(&mut out, chars[i]);
                    i += 1;
                }
                continue;
            }
        }

        if ch == '"' {
            out.push('"');
            i += 1;
            let mut escaped = false;
            while i < n {
                let c = chars[i];
                if escaped {
                    escaped = false;
                    // A `\` + newline continuation must keep the newline —
                    // the whole pass is line-preserving (audit N03).
                    push_masked_char(&mut out, c);
                    i += 1;
                    continue;
                }
                if c == '\\' {
                    escaped = true;
                    out.push(' ');
                    i += 1;
                    continue;
                }
                if c == '"' {
                    out.push('"');
                    i += 1;
                    break;
                }
                push_masked_char(&mut out, c);
                i += 1;
            }
            continue;
        }

        if ch == '\''
            && let Some(end) = char_literal_end(&chars, i)
        {
            for &c in &chars[i..=end] {
                out.push(c);
            }
            i = end + 1;
            continue;
        }

        out.push(ch);
        i += 1;
    }

    out
}

fn is_quote_macro_name(name: &str) -> bool {
    matches!(
        name,
        "quote" | "quote_spanned" | "parse_quote" | "parse_quote_spanned"
    )
}

fn quote_close_delimiter(open: char) -> Option<char> {
    match open {
        '(' => Some(')'),
        '[' => Some(']'),
        '{' => Some('}'),
        _ => None,
    }
}

fn skip_quote_comment_chars(chars: &[char], i: usize) -> Option<usize> {
    if i + 1 >= chars.len() || chars[i] != '/' {
        return None;
    }
    if chars[i + 1] == '/' {
        let mut j = i + 2;
        while j < chars.len() && chars[j] != '\n' {
            j += 1;
        }
        return Some(j);
    }
    if chars[i + 1] == '*' {
        let mut j = i + 2;
        let mut depth = 1usize;
        while j + 1 < chars.len() && depth > 0 {
            if chars[j] == '/' && chars[j + 1] == '*' {
                depth += 1;
                j += 2;
            } else if chars[j] == '*' && chars[j + 1] == '/' {
                depth -= 1;
                j += 2;
            } else {
                j += 1;
            }
        }
        return Some(j.min(chars.len()));
    }
    None
}

fn skip_quote_string_chars(chars: &[char], i: usize) -> Option<usize> {
    let n = chars.len();
    if i >= n {
        return None;
    }
    let mut j = i;
    if chars[j] == 'b' {
        if j + 1 < n && (chars[j + 1] == '"' || chars[j + 1] == 'r') {
            j += 1;
        } else {
            return None;
        }
    }
    if j < n && chars[j] == 'r' {
        let mut k = j + 1;
        let mut hashes = 0usize;
        while k < n && chars[k] == '#' {
            hashes += 1;
            k += 1;
        }
        if k >= n || chars[k] != '"' {
            return None;
        }
        k += 1;
        while k < n {
            if chars[k] == '"' {
                let mut seen = 0usize;
                while seen < hashes && k + 1 + seen < n && chars[k + 1 + seen] == '#' {
                    seen += 1;
                }
                if seen == hashes {
                    return Some(k + 1 + hashes);
                }
            }
            k += 1;
        }
        return Some(n);
    }
    if j < n && chars[j] == '"' {
        j += 1;
        while j < n {
            if chars[j] == '\\' {
                j = (j + 2).min(n);
                continue;
            }
            if chars[j] == '"' {
                return Some(j + 1);
            }
            j += 1;
        }
        return Some(n);
    }
    None
}

fn push_masked_char(out: &mut String, c: char) {
    if c == '\n' {
        out.push(c);
    } else {
        out.push_str(&"    "[..c.len_utf8()]);
    }
}

fn push_blanked_preserving_newlines(out: &mut String, slice: &[char]) {
    for &c in slice {
        push_masked_char(out, c);
    }
}

/// Blank token-stream bodies of `quote!` / `quote_spanned!` / `parse_quote!` /
/// `parse_quote_spanned!` macro invocations while preserving line numbers and
/// comments/string boundaries. Generated Rust syntax inside `parse_quote!(pub fn ...)`
/// is quoted template tokens, not a declaration in the host module.
pub(crate) fn strip_quote_macro_bodies(content: &str) -> String {
    let chars: Vec<char> = content.chars().collect();
    let n = chars.len();
    let mut out = String::with_capacity(content.len());
    let mut i = 0usize;

    while i < n {
        if let Some(end) = skip_quote_comment_chars(&chars, i) {
            for &c in &chars[i..end] {
                out.push(c);
            }
            i = end;
            continue;
        }
        if let Some(end) = skip_quote_string_chars(&chars, i) {
            for &c in &chars[i..end] {
                out.push(c);
            }
            i = end;
            continue;
        }
        if chars[i] == '\''
            && let Some(end) = char_literal_end(&chars, i)
        {
            for &c in &chars[i..=end] {
                out.push(c);
            }
            i = end + 1;
            continue;
        }

        let is_ident_start = chars[i].is_ascii_alphabetic() || chars[i] == '_';
        let left_bounded = i == 0 || !(chars[i - 1].is_ascii_alphanumeric() || chars[i - 1] == '_');
        if is_ident_start && left_bounded {
            let mut j = i + 1;
            while j < n && (chars[j].is_ascii_alphanumeric() || chars[j] == '_') {
                j += 1;
            }
            let ident: String = chars[i..j].iter().collect();
            if is_quote_macro_name(&ident) {
                let mut k = j;
                while k < n && chars[k].is_ascii_whitespace() {
                    k += 1;
                }
                if k < n && chars[k] == '!' {
                    k += 1;
                    loop {
                        if k < n && chars[k].is_ascii_whitespace() {
                            k += 1;
                            continue;
                        }
                        if let Some(comment_end) = skip_quote_comment_chars(&chars, k) {
                            k = comment_end;
                            continue;
                        }
                        break;
                    }
                    if k < n
                        && let Some(close_delim) = quote_close_delimiter(chars[k])
                    {
                        let open_delim = chars[k];
                        for &c in &chars[i..=k] {
                            out.push(c);
                        }
                        let mut cur = k + 1;
                        let mut depth = 1usize;
                        while cur < n && depth > 0 {
                            if let Some(comment_end) = skip_quote_comment_chars(&chars, cur) {
                                push_blanked_preserving_newlines(
                                    &mut out,
                                    &chars[cur..comment_end],
                                );
                                cur = comment_end;
                                continue;
                            }
                            if let Some(str_end) = skip_quote_string_chars(&chars, cur) {
                                push_blanked_preserving_newlines(&mut out, &chars[cur..str_end]);
                                cur = str_end;
                                continue;
                            }
                            if chars[cur] == '\''
                                && let Some(char_end) = char_literal_end(&chars, cur)
                            {
                                push_blanked_preserving_newlines(&mut out, &chars[cur..=char_end]);
                                cur = char_end + 1;
                                continue;
                            }
                            let c = chars[cur];
                            if c == open_delim {
                                depth += 1;
                                out.push(' ');
                            } else if c == close_delim {
                                depth -= 1;
                                if depth == 0 {
                                    out.push(c);
                                } else {
                                    out.push(' ');
                                }
                            } else {
                                push_masked_char(&mut out, c);
                            }
                            cur += 1;
                        }
                        i = cur;
                        continue;
                    }
                }
            }
            for &c in &chars[i..j] {
                out.push(c);
            }
            i = j;
            continue;
        }

        out.push(chars[i]);
        i += 1;
    }

    out
}

/// If `chars[start]` (a `'`) opens a char literal, return the index of its
/// closing `'`. Handles a plain char (`'x'`), a backslash escape (`'\n'`,
/// `'\''`, `'\\'`), and a unicode escape (`'\u{1F600}'`). Returns `None` for
/// anything that does not close this way — in particular a lifetime
/// (`'a`, `'static`) never has a bare closing `'` and is left alone.
pub(super) fn char_literal_end(chars: &[char], start: usize) -> Option<usize> {
    let mut i = start + 1;
    if chars.get(i) == Some(&'\\') {
        i += 1;
        match chars.get(i) {
            Some('u') if chars.get(i + 1) == Some(&'{') => {
                i += 2;
                while chars.get(i).is_some_and(|c| *c != '}') {
                    i += 1;
                }
                if chars.get(i) == Some(&'}') {
                    i += 1;
                } else {
                    return None;
                }
            }
            Some(_) => i += 1,
            None => return None,
        }
    } else {
        i += 1;
    }
    if chars.get(i) == Some(&'\'') {
        Some(i)
    } else {
        None
    }
}

/// Drop Rust comments that sit outside string and character literals.
///
/// A comment is whitespace: it becomes one space so adjacent tokens do not
/// glue together. Text inside literals is copied unchanged, including
/// comment-like sequences and raw-string payloads. Lifetimes are not
/// character literals and are left alone.
pub(super) fn strip_rust_comments_outside_literals(content: &str) -> String {
    let chars: Vec<char> = content.chars().collect();
    let n = chars.len();
    let mut out = String::with_capacity(content.len());
    let mut i = 0usize;
    while i < n {
        if chars[i] == '/' && chars.get(i + 1) == Some(&'/') {
            out.push(' ');
            i += 2;
            while i < n && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if chars[i] == '/' && chars.get(i + 1) == Some(&'*') {
            out.push(' ');
            i += 2;
            let mut depth = 1usize;
            while i < n && depth > 0 {
                if chars[i] == '/' && chars.get(i + 1) == Some(&'*') {
                    depth += 1;
                    i += 2;
                } else if chars[i] == '*' && chars.get(i + 1) == Some(&'/') {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        if let Some(end) = rust_literal_end(&chars, i) {
            for &c in &chars[i..end] {
                out.push(c);
            }
            i = end;
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// Exclusive end of a string, raw string, byte string, or char literal
/// starting at `start`. `None` for lifetimes and ordinary identifiers.
fn rust_literal_end(chars: &[char], start: usize) -> Option<usize> {
    let mut j = start;
    if chars.get(j) == Some(&'b') {
        j += 1;
    }
    if chars.get(j) == Some(&'r') {
        let mut k = j + 1;
        let mut hashes = 0usize;
        while chars.get(k) == Some(&'#') {
            hashes += 1;
            k += 1;
        }
        if chars.get(k) == Some(&'"') {
            let mut i = k + 1;
            while i < chars.len() {
                if chars[i] == '"' {
                    let mut m = i + 1;
                    let mut seen = 0usize;
                    while seen < hashes && chars.get(m) == Some(&'#') {
                        seen += 1;
                        m += 1;
                    }
                    if seen == hashes {
                        return Some(m);
                    }
                }
                i += 1;
            }
            return Some(chars.len());
        }
    }
    if chars.get(start) == Some(&'b') && chars.get(start + 1) == Some(&'"') {
        return Some(scan_escaped_string(chars, start + 2));
    }
    if chars.get(start) == Some(&'"') {
        return Some(scan_escaped_string(chars, start + 1));
    }
    if chars.get(start) == Some(&'\'') {
        return char_literal_end(chars, start).map(|end| end + 1);
    }
    None
}

fn scan_escaped_string(chars: &[char], mut i: usize) -> usize {
    let mut escaped = false;
    while i < chars.len() {
        let c = chars[i];
        i += 1;
        if escaped {
            escaped = false;
            continue;
        }
        if c == '\\' {
            escaped = true;
            continue;
        }
        if c == '"' {
            return i;
        }
    }
    chars.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_strip_function_body_uses() {
        let content = r#"
use crate::types::Foo;

fn bar() {
    use std::io;
    let x = 1;
}

use crate::types::Bar;
"#;
        let stripped = strip_function_body_uses(content);
        assert!(stripped.contains("use crate::types::Foo"));
        assert!(stripped.contains("use crate::types::Bar"));
        // Inner fn-body `use` must survive — they are real consumer edges (fail.md:2900).
        assert!(stripped.contains("use std::io"));
    }

    #[test]
    fn test_strip_cfg_test_modules_inline() {
        let content = r#"
use crate::types::Foo;

#[cfg(test)]
mod tests {
    use super::*;
    fn test_foo() {}
}

fn main() {}
"#;
        let stripped = strip_cfg_test_modules(content);
        assert!(stripped.contains("use crate::types::Foo"));
        assert!(stripped.contains("fn main()"));
        assert!(!stripped.contains("mod tests"));
        assert!(!stripped.contains("test_foo"));
    }

    #[test]
    fn test_strip_cfg_test_modules_external() {
        let content = r#"
use crate::types::Foo;

#[cfg(test)]
mod env_tests;

fn main() {}
"#;
        let stripped = strip_cfg_test_modules(content);
        assert!(stripped.contains("use crate::types::Foo"));
        assert!(stripped.contains("fn main()"));
        assert!(!stripped.contains("env_tests"));
    }

    #[test]
    fn test_strip_comments_line() {
        let content = "let x = 1; // this is a comment\nlet y = 2;";
        let stripped = strip_comments(content);
        assert_eq!(stripped, "let x = 1; \nlet y = 2;");
    }

    #[test]
    fn test_strip_comments_block() {
        let content = "let x = 1; /* block */ let y = 2;";
        let stripped = strip_comments(content);
        assert_eq!(stripped, "let x = 1;  let y = 2;");
    }

    #[test]
    fn test_strip_cfg_attributes() {
        let content = "#[derive(Debug)] struct Foo;";
        let stripped = strip_cfg_attributes(content);
        assert_eq!(stripped, " struct Foo;");
    }

    #[test]
    fn test_find_balanced_bracket() {
        assert_eq!(find_balanced_bracket("foo]"), 3);
        assert_eq!(find_balanced_bracket("foo[bar]]"), 8);
        assert_eq!(find_balanced_bracket(""), 0);
    }

    #[test]
    fn strip_string_spans_blanks_plain_string_body_only() {
        let content = r#"let s = "hello";"#;
        assert_eq!(strip_string_spans(content), r#"let s = "     ";"#);
    }

    #[test]
    fn strip_string_spans_honors_escaped_quotes_and_backslashes() {
        // Body is `a\"b` (4 source characters: a, \, ", b) — the escaped
        // quote must NOT terminate the literal early.
        let content = r#"let s = "a\"b";"#;
        assert_eq!(strip_string_spans(content), r#"let s = "    ";"#);
    }

    #[test]
    fn strip_string_spans_blanks_raw_string_body_with_hashes() {
        // `r##"..."##`: the body contains an embedded `"` that is NOT
        // followed by two `#`, so it must not close the literal early; only
        // the trailing `"##` closes it.
        let content = r###"let s = r##"a "b" c"##;"###;
        assert_eq!(
            strip_string_spans(content),
            r###"let s = r##"       "##;"###
        );
    }

    #[test]
    fn strip_string_spans_blanks_raw_byte_string_body() {
        let content = r##"let s = br#"raw"#;"##;
        assert_eq!(strip_string_spans(content), r##"let s = br#"   "#;"##);
    }

    #[test]
    fn strip_string_spans_preserves_newlines_inside_string_body() {
        let content = "let s = \"a\nb\";";
        let stripped = strip_string_spans(content);
        assert_eq!(stripped, "let s = \" \n \";");
        assert_eq!(
            stripped.lines().count(),
            content.lines().count(),
            "line count must be preserved so line-based offsets stay plausible"
        );
    }

    #[test]
    fn strip_string_spans_leaves_char_literals_untouched() {
        // A `"` embedded in a char literal (`'"'`) must never be mistaken for
        // a string opener — the char literal passes through byte-for-byte,
        // and the real string right after it is still blanked correctly.
        let content = r#"let c = '"'; let s = "ok";"#;
        assert_eq!(strip_string_spans(content), r#"let c = '"'; let s = "  ";"#);
    }

    #[test]
    fn strip_string_spans_leaves_lifetimes_and_escaped_char_literals_alone() {
        let content = r"fn f<'a>(x: &'a str) { let c = '\''; let n = '\n'; }";
        let stripped = strip_string_spans(content);
        // No string literals at all in this fixture — nothing should change.
        assert_eq!(stripped, content);
    }
    #[test]
    fn quote_in_line_comment_does_not_open_a_string() {
        // Audit N03: a lone `"` inside a comment used to flip the lexer into
        // string state and blank every following declaration.
        let src = "// a lone \" in a comment\npub fn real() {}\n";
        let out = strip_string_spans(src);
        assert!(
            out.contains("pub fn real() {}"),
            "real code after a commented quote must survive, got: {out:?}"
        );
    }

    #[test]
    fn quote_in_block_comment_does_not_open_a_string() {
        let src = "/* say \" here */\npub fn real() {}\n";
        let out = strip_string_spans(src);
        assert!(
            out.contains("pub fn real() {}"),
            "real code after a block-commented quote must survive, got: {out:?}"
        );
    }

    #[test]
    fn quote_in_nested_block_comment_does_not_open_a_string() {
        // Rust block comments nest.
        let src = "/* outer /* \" */ still comment */\npub fn real() {}\n";
        let out = strip_string_spans(src);
        assert!(
            out.contains("pub fn real() {}"),
            "nested block comments must be honored, got: {out:?}"
        );
    }

    #[test]
    fn escaped_newline_in_string_keeps_the_line_count() {
        // Audit N03: the escape branch replaced `\\` + newline with a space,
        // breaking the documented line-preserving contract.
        let src = "let s = \"a\\\n b\";\npub fn real() {}\n";
        let out = strip_string_spans(src);
        assert_eq!(
            out.lines().count(),
            src.lines().count(),
            "line count must be preserved through a string continuation, got: {out:?}"
        );
        assert!(out.contains("pub fn real() {}"));
    }

    #[test]
    fn strip_quote_macro_bodies_blanks_generated_decls_and_keeps_lines() {
        let src = r#"
fn verify() {
    let expected: ImplItemFn = syn::parse_quote!(
        pub async fn paste_text_from_overlay(
            &self,
            text: String,
        ) -> Result<OverlayPasteResult> {}
    );
    let spanned = syn::parse_quote_spanned!(span =>
        pub fn x() { let close_in_str = ")"; }
    );
    let quoted = quote::quote! {
        pub struct Phantom;
    };
}
pub fn real_after() {}
fn ok() { my_quote!(pub fn real_macro() {}); }
"#;
        let out = strip_quote_macro_bodies(src);
        assert_eq!(out.lines().count(), src.lines().count());
        assert!(!out.contains("paste_text_from_overlay"), "{out}");
        assert!(!out.contains("Phantom"), "{out}");
        assert!(!out.contains("fn x()"), "{out}");
        assert!(out.contains("pub fn real_after() {}"), "{out}");
        assert!(out.contains("pub fn real_macro() {}"), "{out}");
    }

    #[test]
    fn strip_rust_comments_outside_literals_keeps_literal_text() {
        let stripped = strip_rust_comments_outside_literals(
            r##"concat!(/* event, chosen */ "phone-", "call-saved")"##,
        );
        assert_eq!(stripped, r##"concat!(  "phone-", "call-saved")"##);
        let raw = r##"r#"/* event */ // still"#"##;
        assert_eq!(strip_rust_comments_outside_literals(raw), raw);
        let ch = "let c = '('; let s = \"//\";";
        assert_eq!(strip_rust_comments_outside_literals(ch), ch);
        let life = strip_rust_comments_outside_literals("fn f<'a>(x: &'a str) {}");
        assert_eq!(life, "fn f<'a>(x: &'a str) {}");
    }
}
