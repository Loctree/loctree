//! Bounded symbol body / source-range retrieval.
//!
//! Closes the "Loctree got me to the door, grep opened it" gap: once
//! `where-symbol` locates a symbol's defining file + line, this module
//! returns the bounded source text of that symbol's body without the agent
//! ever shelling out to `grep`/`sed`/`awk`.
//!
//! Body extraction resolves a real extent whenever the language allows it:
//! brace balancing (Rust, Swift, TS/JS, C-family), bracket balancing for
//! assignment-opened collections, indentation blocks for Python `def`/`class`,
//! and single-statement lines. Only when no extent can be proven does it fall
//! back to a fixed line window — and that fallback is reported as
//! `truncated: true` with `extent: "window"`, because an unproven boundary is
//! not a closed body. Output limits apply only when explicitly requested, with truncation
//! metadata; a monster line requires an explicit character-limit choice.
//!
//! 𝚅𝚒𝚋𝚎𝚌𝚛𝚊𝚏𝚝𝚎𝚍. with AI Agents by Vetcoders (c)2024-2026 LibraxisAI

use serde::{Deserialize, Serialize};

use crate::analyzer::search::literal_fuzzy_suggestions;
use crate::query::{MemberWalk, ModuleDeclaration, module_declarations, query_where_symbol_with};
use crate::snapshot::Snapshot;

/// A source line this large requires an explicit output choice. This is an
/// output guard only: analysis and persisted snapshots retain all source facts.
pub const MONSTER_LINE_BYTES: usize = 1024 * 1024;

/// Exact character-limit accounting, present only after an explicit cap cuts
/// the returned source. Characters are Unicode scalar values, not bytes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BodyReadLimit {
    pub max_chars: usize,
    pub total_chars: usize,
    pub returned_chars: usize,
}

/// An actionable refusal to emit oversized source without the caller's choice.
#[derive(Debug, Clone, Serialize)]
pub struct BodyReadError {
    pub code: &'static str,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line_bytes: Option<usize>,
}

impl std::fmt::Display for BodyReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.message.fmt(f)
    }
}

impl std::error::Error for BodyReadError {}

/// Apply only caller-selected output limits. Without a choice, a monster line
/// returns a warning/error rather than a silently shortened or enormous reply.
/// The check precedes mutation so a refusal never leaves a partial result.
pub fn apply_read_limits(
    bodies: &mut [SymbolBody],
    max_chars: Option<usize>,
    no_limit: bool,
) -> Result<(), BodyReadError> {
    if max_chars == Some(0) || (max_chars.is_some() && no_limit) {
        return Err(BodyReadError {
            code: "invalid_read_limits",
            message:
                "Choose a positive --max-chars (max_chars), or --no-limit (no_limit), not both."
                    .into(),
            file: None,
            line: None,
            line_bytes: None,
        });
    }
    if max_chars.is_none() && !no_limit {
        for body in bodies.iter() {
            if let Some((offset, line)) = body
                .source
                .lines()
                .enumerate()
                .find(|(_, line)| line.len() >= MONSTER_LINE_BYTES)
            {
                let line_number = body.start_line + offset;
                return Err(BodyReadError {
                    code: "monster_line_requires_opt_in",
                    message: format!(
                        "Monster source line: {}:{line_number} is {} bytes (at least 1 MiB). Retry with --max-chars <N> (max_chars) to cap the read, or --no-limit (no_limit=true) for full output. The snapshot is complete.",
                        body.file,
                        line.len()
                    ),
                    file: Some(body.file.clone()),
                    line: Some(line_number),
                    line_bytes: Some(line.len()),
                });
            }
        }
    }
    if let Some(cap) = max_chars {
        for body in bodies {
            let total_chars = body.source.chars().count();
            if let Some((end, _)) = body.source.char_indices().nth(cap) {
                body.source.truncate(end);
                body.end_line = body.start_line + body.source.lines().count().saturating_sub(1);
                body.truncated = true;
                body.read_limit = Some(BodyReadLimit {
                    max_chars: cap,
                    total_chars,
                    returned_chars: cap,
                });
            }
        }
    }
    Ok(())
}

/// Fallback line window (lines after the definition line) for symbols whose
/// body extent could not be proven by any structural strategy.
const FALLBACK_WINDOW: usize = 40;

/// Extent proven by `{...}` brace balancing.
pub const EXTENT_BRACE: &str = "brace";
/// Extent proven by balancing an assignment-opened `(`/`[` collection.
pub const EXTENT_BRACKET: &str = "bracket";
/// Extent proven by Python indentation-block scanning (`def`/`class`).
pub const EXTENT_INDENT: &str = "indent";
/// Extent proven by a statement terminator: a complete single-line statement,
/// or a multi-line definition whose depth-0 `;` comes before any body `{`
/// (bodiless trait method, `extern`/`declare` signature, type alias).
pub const EXTENT_LINE: &str = "line";
/// No extent proven — fixed fallback window; always reported truncated.
pub const EXTENT_WINDOW: &str = "window";

/// A bounded source body for a single symbol definition.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SymbolBody {
    /// Symbol name that was queried.
    pub symbol: String,
    /// File the body was extracted from (repo-relative path).
    pub file: String,
    /// 1-based start line of the body.
    pub start_line: usize,
    /// 1-based end line of the body (inclusive) actually returned.
    pub end_line: usize,
    /// Detected language (file extension, lowercase) or "unknown".
    pub language: String,
    /// Bounded source text (already capped to `line_cap`).
    pub source: String,
    /// True if the returned source is not provably the complete body: either
    /// the body exceeded `line_cap`, or no closing boundary could be proven
    /// (`extent == "window"`).
    pub truncated: bool,
    /// Total lines the full body would have spanned (pre-cap). For
    /// `extent == "window"` this is the window size, not a proven body length.
    pub total_lines: usize,
    /// Explicit line cap, or null when the read is unlimited.
    pub line_cap: Option<usize>,
    /// How the end boundary was determined: `"brace"`, `"bracket"`,
    /// `"indent"`, `"line"`, or `"window"` (unproven fallback).
    pub extent: String,
    /// Explicit character truncation of the returned read, never stored facts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_limit: Option<BodyReadLimit>,
}

/// A symbol exported by the module a `body` query was redirected to.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModuleSymbol {
    /// Exported symbol name — the thing that actually has a body.
    pub name: String,
    /// Export kind as indexed (`function`, `struct`, `decl`, ...).
    pub kind: String,
    /// File the symbol is defined in.
    pub file: String,
    /// 1-based definition line, when indexed.
    pub line: Option<usize>,
}

/// A name-similarity hint carried alongside a module redirect.
///
/// Scored by the single fuzzy engine
/// ([`crate::analyzer::search::literal_fuzzy_suggestions`]) — this type only
/// gives the same suggestions an owned, round-trippable wire shape, it does not
/// re-implement the scoring.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BodySuggestion {
    /// Suggested symbol name.
    pub symbol: String,
    /// Where the suggestion lives (`export in <path>` or `file path`).
    pub file: String,
    /// Definition line, when known.
    pub line: Option<usize>,
    /// Similarity score in `0.0..=1.0`.
    pub score: f64,
    /// Always `"fuzzy"` — provenance marker; a suggestion is not evidence.
    pub source: String,
}

/// The answer `body` gives when the queried name is a MODULE, not a symbol
/// with a source body.
///
/// A module declaration has no body to return, but the engine knows exactly
/// what the asker wanted: the module's file and the symbols inside it. Without
/// this, `body` emitted "(no source body found)" and pointed at `where-symbol`,
/// which — before module declarations became definition sites — answered
/// "(no results)": three surfaces, zero conclusions.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModuleRedirect {
    /// The module name that was queried.
    pub module: String,
    /// Every `mod <name>;` declaration site found.
    pub declarations: Vec<ModuleDeclaration>,
    /// Symbols exported by the module's file(s) — the real body candidates.
    pub symbols: Vec<ModuleSymbol>,
    /// Name-similarity hints (`health_score` -> `HealthScore`), reused from the
    /// same fuzzy engine `find --json` already surfaces.
    pub suggestions: Vec<BodySuggestion>,
}

/// Maximum module symbols listed in a redirect before the tail is elided.
pub const MODULE_REDIRECT_SYMBOL_CAP: usize = 12;
/// Maximum fuzzy suggestions carried by a redirect.
const MODULE_REDIRECT_SUGGESTION_CAP: usize = 5;

/// Aggregate result of a `loct body <symbol>` lookup.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BodyResult {
    /// Symbol name queried.
    pub symbol: String,
    /// Bodies found (one per defining file/line).
    pub bodies: Vec<SymbolBody>,
    /// Present when the queried name is a module: where it is declared, what
    /// it resolves to, and which symbols inside it do have bodies. `None` for
    /// ordinary symbol queries, so existing consumers see an unchanged shape.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub module_redirect: Option<ModuleRedirect>,
}

impl BodyResult {
    /// Keep only bodies defined in `file`, matching either the exact
    /// repo-relative path or a path-component suffix (`src/a.rs` matches
    /// `crate/src/a.rs` but not `crate/miscsrc/a.rs`). `None`/empty filter
    /// keeps every candidate. This is the shared disambiguation used by the
    /// CLI `--file` flag and the LSP `loctree/body` `file` param.
    pub fn filtered_to_file(mut self, file: Option<&str>) -> Self {
        if let Some(needle) = file.filter(|f| !f.is_empty()) {
            let needle_norm = needle.replace('\\', "/");
            let clean_needle = needle_norm.strip_prefix('/').unwrap_or(&needle_norm);
            let suffix = format!("/{clean_needle}");
            self.bodies.retain(|b| {
                let file_norm = b.file.replace('\\', "/");
                file_norm == clean_needle || file_norm.ends_with(&suffix)
            });
        }
        self
    }
}

/// Derive a lowercase language tag from a file path's extension.
fn language_of(path: &str) -> String {
    path.rsplit('.')
        .next()
        .filter(|ext| *ext != path)
        .map(|ext| ext.to_lowercase())
        .unwrap_or_else(|| "unknown".to_string())
}

/// If `line` is a plain assignment whose right-hand side opens a collection
/// (`(` tuple, `[` list/slice, `&[` ref-slice, `{` dict/block), return the byte offset
/// just after the `=` and the extent kind (`EXTENT_BRACKET` or `EXTENT_BRACE`).
///
/// Returns `None` for `==`/`<=`/augmented/walrus operators, and for `def f(...):`
/// (its paren is not preceded by a plain `=`). The returned offset is where
/// bracket/brace balancing should begin counting on the first line.
fn assignment_collection_rhs(line: &str) -> Option<(usize, &'static str)> {
    let bytes = line.as_bytes();
    let mut i = 0;
    let mut paren: i32 = 0;
    while i < bytes.len() {
        if bytes[i] == b'(' {
            paren += 1;
            i += 1;
            continue;
        }
        if bytes[i] == b')' {
            if paren > 0 {
                paren -= 1;
            }
            i += 1;
            continue;
        }
        if bytes[i] == b'=' && paren == 0 {
            let next = bytes.get(i + 1).copied().unwrap_or(b' ');
            if next == b'=' {
                i += 2;
                continue;
            }
            let prev = if i > 0 { bytes[i - 1] } else { b' ' };
            if matches!(
                prev,
                b'!' | b'<'
                    | b'>'
                    | b'+'
                    | b'-'
                    | b'*'
                    | b'/'
                    | b'%'
                    | b'&'
                    | b'|'
                    | b'^'
                    | b'@'
                    | b':'
                    | b'~'
                    | b'='
            ) {
                return None;
            }
            let rhs = line[i + 1..].trim_start();
            let inner = rhs.strip_prefix('&').map(str::trim_start).unwrap_or(rhs);
            let inner = inner
                .strip_prefix("mut")
                .map(str::trim_start)
                .unwrap_or(inner);
            let inner = inner.trim_start();
            if (inner.starts_with('(') && !rhs.contains("=>")) || inner.starts_with('[') {
                return Some((i + 1, EXTENT_BRACKET));
            }
            if inner.starts_with('{') {
                return Some((i + 1, EXTENT_BRACE));
            }
            return None;
        }
        i += 1;
    }
    None
}

/// Advance through a `/* ... */` comment.
///
/// `idx` points at `/` when `resume` is false, or at the first unread
/// character of a comment that opened on an earlier line. The returned index
/// is past `*/` when the comment closes on this line; otherwise it is
/// `chars.len()` and the comment stays open.
fn advance_block_comment(chars: &[char], idx: usize, resume: bool) -> (usize, bool) {
    let mut j = if resume { idx } else { idx.saturating_add(2) };
    while j + 1 < chars.len() {
        if chars[j] == '*' && chars[j + 1] == '/' {
            return (j + 2, false);
        }
        j += 1;
    }
    (chars.len(), true)
}

/// Skip a block comment when `python` is false.
///
/// Returns the next index to scan. `None` means `idx` is ordinary code.
/// Python has no `/* */` comments; treating `#` as one would hide real code.
fn skip_block_comment_at(
    chars: &[char],
    idx: usize,
    in_block: &mut bool,
    python: bool,
) -> Option<usize> {
    if python {
        return None;
    }
    if *in_block {
        let (next, still) = advance_block_comment(chars, idx, true);
        *in_block = still;
        return Some(next);
    }
    if chars.get(idx) == Some(&'/') && chars.get(idx + 1) == Some(&'*') {
        let (next, still) = advance_block_comment(chars, idx, false);
        *in_block = still;
        return Some(next);
    }
    None
}

/// A TypeScript `<` opens a generic when it hugs a name, or when the previous
/// code character is `=`, `(`, or `,` (`const f = <T>`, `fn(<T>`, `a, <T>`).
/// Rust always tracks angles. A spaced `n < 10` stays a comparison.
fn opens_generic_angle(rust: bool, chars: &[char], idx: usize, prev_sig: Option<char>) -> bool {
    if rust {
        return true;
    }
    if idx
        .checked_sub(1)
        .and_then(|prev| chars.get(prev))
        .is_some_and(|prev| prev.is_alphanumeric() || matches!(prev, '_' | '$'))
    {
        return true;
    }
    matches!(prev_sig, Some('=' | '(' | ','))
}

/// True when `idx` is immediately after `word`, ignoring whitespace.
fn preceded_by_word(chars: &[char], idx: usize, word: &str) -> bool {
    let mut end = idx;
    while end > 0 && chars[end - 1].is_whitespace() {
        end -= 1;
    }
    let mut start = end;
    for ch in word.chars().rev() {
        if start == 0 || chars[start - 1] != ch {
            return false;
        }
        start -= 1;
    }
    start == 0 || !(chars[start - 1].is_ascii_alphanumeric() || chars[start - 1] == '_')
}

fn is_py_block_opener(stripped: &str) -> bool {
    stripped.starts_with("def ")
        || stripped.starts_with("async def ")
        || stripped.starts_with("class ")
}

/// The `def`/`class` a decorator stack belongs to, or `start_idx` when it
/// already is that opener. `None` when the line is neither.
fn python_def_index(lines: &[&str], start_idx: usize) -> Option<usize> {
    let stripped = lines.get(start_idx)?.trim_start();
    if is_py_block_opener(stripped) {
        return Some(start_idx);
    }
    if !stripped.starts_with('@') {
        return None;
    }
    let end = (start_idx + 32).min(lines.len());
    let mut index = start_idx + 1;
    while index < end {
        let candidate = lines[index].trim_start();
        if candidate.is_empty() || candidate.starts_with('#') || candidate.starts_with('@') {
            index += 1;
            continue;
        }
        if is_py_block_opener(candidate) {
            return Some(index);
        }
        return None;
    }
    None
}

/// Walk up over a contiguous `@decorator` stack sitting on `def_idx`.
fn decorator_source_start(lines: &[&str], def_idx: usize) -> usize {
    let mut start = def_idx;
    while start > 0 && lines[start - 1].trim_start().starts_with('@') {
        start -= 1;
    }
    start
}

/// Bracket-balanced scan over `(`/`[`/`{` (and their closers), starting at
/// `start_idx` from byte offset `first_byte_offset` on that line. Returns the
/// 0-based line index where the outermost bracket closes, or `None` if it never
/// balances. Shares the quote/escape/comment shielding of the brace scanner so
/// brackets inside strings or comments do not derail the count.
fn extract_bracket_balanced(
    lines: &[&str],
    start_idx: usize,
    first_byte_offset: usize,
    language: &str,
) -> Option<usize> {
    let rust_quotes = language == "rs";
    let python = is_python_family(language);
    let mut depth: i32 = 0;
    let mut started = false;
    let mut in_string: Option<char> = None;
    let mut in_block = false;
    for (i, line) in lines.iter().enumerate().skip(start_idx) {
        let chars: Vec<char> = line.chars().collect();
        let mut escaped = false;
        let mut idx = if i == start_idx {
            line[..first_byte_offset.min(line.len())].chars().count()
        } else {
            0
        };
        while idx < chars.len() {
            let ch = chars[idx];
            // Strings win over `/* */`: a comment marker inside quotes is text.
            if let Some(q) = in_string {
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == q {
                    in_string = None;
                }
                idx += 1;
                continue;
            }
            if let Some(next) = skip_block_comment_at(&chars, idx, &mut in_block, python) {
                idx = next;
                continue;
            }
            match ch {
                '"' | '`' => in_string = Some(ch),
                '\'' => {
                    if rust_quotes {
                        let opens_char_literal =
                            chars.get(idx + 1) == Some(&'\\') || chars.get(idx + 2) == Some(&'\'');
                        if opens_char_literal {
                            in_string = Some('\'');
                        }
                    } else {
                        in_string = Some('\'');
                    }
                }
                // Python `#` and C-family `//` comments run to end-of-line.
                '#' => break,
                '/' if chars.get(idx + 1) == Some(&'/') => break,
                '(' | '[' | '{' => {
                    depth += 1;
                    started = true;
                }
                ')' | ']' | '}' => {
                    depth -= 1;
                    if started && depth == 0 {
                        return Some(i);
                    }
                }
                _ => {}
            }
            idx += 1;
        }
    }
    None
}

/// True for languages whose blocks are indentation-scoped and comments start
/// with `#` (the Python family).
fn is_python_family(language: &str) -> bool {
    matches!(language, "py" | "pyi" | "pyw")
}

/// Indentation-block extent for a Python `def`/`class` at `start_idx`.
///
/// Returns the 0-based index of the last statement line of the block: the
/// scan first balances a multi-line signature paren (if any), then walks
/// forward until the first non-blank, non-comment line whose indentation is
/// at or below the definition line's. Blank and comment-only lines neither
/// end nor extend the block, matching Python `ast` `end_lineno` semantics.
/// Returns `None` when `start_idx` is not a `def`/`class` line or when an
/// opened signature paren never balances (unprovable extent).
fn python_block_extent(lines: &[&str], start_idx: usize) -> Option<usize> {
    let start_line = lines[start_idx];
    let stripped = start_line.trim_start();
    if !is_py_block_opener(stripped) {
        return None;
    }
    let def_indent = start_line.len() - stripped.len();

    // Multi-line signatures: the body cannot start before the signature's
    // paren closes, and its continuation lines may sit at any indentation.
    let sig_end = match start_line.find('(') {
        Some(offset) => extract_bracket_balanced(lines, start_idx, offset, "py")?,
        None => start_idx,
    };

    let mut last_content = sig_end;
    for (i, line) in lines.iter().enumerate().skip(sig_end + 1) {
        let trimmed = line.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if line.len() - trimmed.len() <= def_indent {
            break;
        }
        last_content = i;
    }
    Some(last_content)
}

/// True when `line` is a complete single-line statement: all brackets balance,
/// no string is left open, and the last code character (ignoring trailing
/// comments) proves completion — `;` for C-family/Rust, or any terminator
/// except `:`/`\`/`=` for the Python family (where a bare `X = 1` has no `;`).
fn line_is_complete_statement(line: &str, language: &str) -> bool {
    let python = is_python_family(language);
    let rust_quotes = language == "rs";
    let chars: Vec<char> = line.chars().collect();
    let mut depth: i32 = 0;
    let mut in_string: Option<char> = None;
    let mut in_block = false;
    let mut escaped = false;
    let mut last_code: Option<char> = None;
    let mut idx = 0;
    while idx < chars.len() {
        let ch = chars[idx];
        if let Some(q) = in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == q {
                in_string = None;
            }
            idx += 1;
            continue;
        }
        if let Some(next) = skip_block_comment_at(&chars, idx, &mut in_block, python) {
            idx = next;
            continue;
        }
        match ch {
            '"' | '`' => in_string = Some(ch),
            '\'' => {
                if rust_quotes {
                    let opens_char_literal =
                        chars.get(idx + 1) == Some(&'\\') || chars.get(idx + 2) == Some(&'\'');
                    if opens_char_literal {
                        in_string = Some('\'');
                    }
                } else {
                    in_string = Some('\'');
                }
            }
            '#' if python => break,
            '/' if chars.get(idx + 1) == Some(&'/') => break,
            '(' | '[' | '{' => {
                depth += 1;
                last_code = Some(ch);
            }
            ')' | ']' | '}' => {
                depth -= 1;
                last_code = Some(ch);
            }
            c if !c.is_whitespace() => last_code = Some(c),
            _ => {}
        }
        idx += 1;
    }
    if depth != 0 || in_string.is_some() {
        return false;
    }
    match last_code {
        None => false,
        Some(last) => {
            if python {
                !matches!(last, ':' | '\\' | '=')
            } else {
                last == ';'
            }
        }
    }
}

/// How far past the definition to search for a depth-0 `{`.
/// A bare 10-line window missed multi-line signatures and fell through to
/// [`FALLBACK_WINDOW`], which then swallowed the next item.
const BRACE_OPENER_LOOKAHEAD_LINES: usize = 200;

/// Where the scan of a definition's signature stops.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SignatureEnd {
    /// A depth-0 `{` at (line index, char column) opens the body.
    Body(usize, usize),
    /// A depth-0 `;` on this line index ends a definition that has no body:
    /// a bodiless trait method, an `extern`/`declare` signature, a type alias,
    /// a tuple struct, an expression statement.
    Terminated(usize),
}

/// Scans the signature from `start_idx` for the first depth-0 `{` (the body)
/// or depth-0 `;` (no body), searching at most
/// [`BRACE_OPENER_LOOKAHEAD_LINES`] lines.
///
/// Parentheses carry across lines so a `{` inside the parameter list is not
/// the body opener. The returned column is the char index of that `{` on its
/// line, so a same-line default object is not treated as the body.
/// A `;` counts only outside `(…)`, `[…]` and type objects; `<…>` does not
/// shield it, since generics never hold a depth-0 `;` and a TS `n < 10;` is a
/// comparison. Python-family sources never terminate on `;`.
/// `None` means neither exists in that range — the caller falls back to the
/// fixed window.
fn find_depth0_body_brace(
    lines: &[&str],
    start_idx: usize,
    language: &str,
) -> Option<SignatureEnd> {
    let end = (start_idx + BRACE_OPENER_LOOKAHEAD_LINES).min(lines.len());
    let rust_quotes = language == "rs";
    let python = is_python_family(language);
    // TypeScript generics (`<T extends { id: string }>`) carry type objects
    // that no punctuation before `{` gives away. JS has no generics, and its
    // JSX `<` would make the same tracking misfire, so it keeps the
    // punctuation rule alone.
    let typescript = matches!(language, "ts" | "tsx" | "mts" | "cts");
    let tracks_angles = rust_quotes || typescript;
    let mut paren_depth: i32 = 0;
    let mut type_brace: i32 = 0;
    // Generic `<…>` depth (Rust and TS) and array `[…]` depth in the
    // signature. Rust has no structural type literals, so a depth-0 `{` there
    // is the body even after `,` (rustfmt's trailing comma closing a
    // multi-line `where` clause). A `{` nested in `<…>`/`[…]` is a
    // const-generic or array-length block; in TS, a constraint object.
    let mut angle_depth: i32 = 0;
    let mut bracket_depth: i32 = 0;
    let mut prev_sig: Option<char> = None;
    let mut in_string: Option<char> = None;
    // A `/* { */` in a signature must not open the body. The comment can
    // span lines, so the flag lives outside the per-line loop. Python has
    // no block comments.
    let mut in_block = false;
    for (offset, line) in lines[start_idx..end].iter().enumerate() {
        let chars: Vec<char> = line.chars().collect();
        let mut escaped = false;
        let mut idx = 0;
        while idx < chars.len() {
            let ch = chars[idx];
            if let Some(q) = in_string {
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == q {
                    in_string = None;
                }
                idx += 1;
                continue;
            }
            if let Some(next) = skip_block_comment_at(&chars, idx, &mut in_block, python) {
                idx = next;
                continue;
            }
            match ch {
                '"' | '`' => in_string = Some(ch),
                '\'' => {
                    if rust_quotes {
                        let opens_char_literal =
                            chars.get(idx + 1) == Some(&'\\') || chars.get(idx + 2) == Some(&'\'');
                        if opens_char_literal {
                            in_string = Some('\'');
                        }
                    } else {
                        in_string = Some('\'');
                    }
                }
                '/' if chars.get(idx + 1) == Some(&'/') => break,
                '#' if python => break,
                '(' => paren_depth += 1,
                ')' => {
                    if paren_depth > 0 {
                        paren_depth -= 1;
                    }
                }
                // In TS a generic `<` hugs its name (`pickFirst<`, `Promise<`)
                // or follows `=`, `(`, or `,` (`const f = <T>`, `fn(<T>`).
                // A spaced `n < 10` is a comparison and must not open a
                // bracket nothing will close. Rust always tracks angles.
                '<' if tracks_angles
                    && paren_depth == 0
                    && type_brace == 0
                    && opens_generic_angle(rust_quotes, &chars, idx, prev_sig) =>
                {
                    angle_depth += 1;
                }
                // `->` and `=>` are arrows, not closing generic brackets.
                '>' if tracks_angles
                    && paren_depth == 0
                    && type_brace == 0
                    && !matches!(prev_sig, Some('-' | '=')) =>
                {
                    angle_depth = (angle_depth - 1).max(0);
                }
                '[' if paren_depth == 0 && type_brace == 0 => bracket_depth += 1,
                ']' if paren_depth == 0 && type_brace == 0 => {
                    bracket_depth = (bracket_depth - 1).max(0);
                }
                ';' if !python && paren_depth == 0 && type_brace == 0 && bracket_depth == 0 => {
                    return Some(SignatureEnd::Terminated(start_idx + offset));
                }
                '{' if paren_depth == 0 && type_brace == 0 => {
                    // A `{` after `:`, `|`, `&`, or `<` is a return-type object,
                    // not the function body. `function f(): { a: number } {`
                    // and a multiline `): { ... } {` both keep the real body.
                    // Rust decides by nesting instead (see `angle_depth`); TS
                    // uses both.
                    let opens_type = if rust_quotes {
                        angle_depth > 0 || bracket_depth > 0
                    } else {
                        (typescript
                            && (angle_depth > 0
                                || preceded_by_word(&chars, idx, "extends")
                                || preceded_by_word(&chars, idx, "implements")))
                            || matches!(
                                prev_sig,
                                Some(':' | '|' | '&' | '<' | '=' | '(' | '[' | ',')
                            )
                    };
                    if opens_type {
                        type_brace = 1;
                    } else {
                        return Some(SignatureEnd::Body(start_idx + offset, idx));
                    }
                }
                '{' if type_brace > 0 => type_brace += 1,
                '}' if type_brace > 0 => type_brace -= 1,
                _ => {}
            }
            if !ch.is_whitespace() {
                prev_sig = Some(ch);
            }
            idx += 1;
        }
    }
    None
}

/// Resolve the 0-based end index of the body at `start_idx`, together with the
/// extent strategy that proved it. `EXTENT_WINDOW` means no strategy could
/// prove a closing boundary — callers must report that as truncated.
fn resolve_extent(lines: &[&str], start_idx: usize, language: &str) -> (usize, &'static str) {
    // Python `def`/`class` first: an indentation block is the real extent, and
    // it must win over the assignment heuristic (a default arg like
    // `def f(x=(1, 2)):` would otherwise be mistaken for a collection const).
    if is_python_family(language)
        && let Some(end_idx) = python_block_extent(lines, start_idx)
    {
        return (end_idx, EXTENT_INDENT);
    }

    // Assignment-opened collection (`NAME = (`/`[`/`{` or `NAME = &[`/`&{`): balance
    // that bracket/brace so a multi-line const returns exactly its own body instead of a
    // fixed window that overshoots into trailing code.
    if let Some((close_idx, extent)) =
        assignment_collection_rhs(lines[start_idx]).and_then(|(off, ext)| {
            extract_bracket_balanced(lines, start_idx, off, language).map(|c| (c, ext))
        })
    {
        return (close_idx, extent);
    }

    // A complete single-line statement (`pub const CAP: usize = 200;`,
    // `X = 1`) ends on its own line. This must run before the brace lookahead,
    // which would otherwise balance an unrelated `{` further down and claim
    // the const plus trailing code as one closed body.
    if line_is_complete_statement(lines[start_idx], language) {
        return (start_idx, EXTENT_LINE);
    }

    // Depth-0 `{` or `;` within BRACE_OPENER_LOOKAHEAD_LINES. A `{` inside the
    // parameter list does not open the body. A `;` before any body ends a
    // multi-line declaration on its own line instead of letting the scan run
    // on into the next item's `{`. Neither in range → window.
    let brace_open = match find_depth0_body_brace(lines, start_idx, language) {
        Some(SignatureEnd::Terminated(end_idx)) => return (end_idx, EXTENT_LINE),
        Some(SignatureEnd::Body(open_idx, open_col)) => Some((open_idx, open_col)),
        None => None,
    };

    if let Some((open_idx, open_col)) = brace_open {
        // Brace-balanced scan from the opening brace itself. Starting at
        // column 0 would close a same-line parameter object before the body.
        let rust_quotes = language == "rs";
        let python = is_python_family(language);
        let mut depth: i32 = 0;
        let mut found_end = open_idx;
        let mut in_string: Option<char> = None;
        let mut in_block = false;
        let mut closed = false;
        'scan: for (i, line) in lines.iter().enumerate().skip(open_idx) {
            let chars: Vec<char> = line.chars().collect();
            let mut escaped = false;
            let mut idx = if i == open_idx { open_col } else { 0 };
            while idx < chars.len() {
                let ch = chars[idx];
                if let Some(q) = in_string {
                    // Inside a string/char literal: consume escapes so that
                    // `'\\'` and `"\""` close where they actually close.
                    // Braces inside the literal, including template literals,
                    // are text and do not change depth.
                    if escaped {
                        escaped = false;
                    } else if ch == '\\' {
                        escaped = true;
                    } else if ch == q {
                        in_string = None;
                    }
                    idx += 1;
                    continue;
                }
                if let Some(next) = skip_block_comment_at(&chars, idx, &mut in_block, python) {
                    idx = next;
                    continue;
                }
                match ch {
                    '"' | '`' => in_string = Some(ch),
                    '\'' => {
                        if rust_quotes {
                            // Rust: `'` opens a char literal only as `'x'` or
                            // `'\...'`. Lifetimes (`&'a`) and loop labels
                            // (`'scan:`) never close, so treating them as
                            // string openers derails brace balancing.
                            let opens_char_literal = chars.get(idx + 1) == Some(&'\\')
                                || chars.get(idx + 2) == Some(&'\'');
                            if opens_char_literal {
                                in_string = Some('\'');
                            }
                        } else {
                            in_string = Some('\'');
                        }
                    }
                    // Line comment: braces/quotes after `//` are not code.
                    '/' if chars.get(idx + 1) == Some(&'/') => break,
                    // Python-family `#` comments: an unmatched `{` in a
                    // comment must not derail dict-const brace balancing.
                    '#' if python => break,
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        if depth == 0 {
                            found_end = i;
                            closed = true;
                            break 'scan;
                        }
                    }
                    _ => {}
                }
                idx += 1;
            }
        }
        if closed {
            return (found_end, EXTENT_BRACE);
        }
    }

    // No provable boundary: fixed window, reported as truncated by callers.
    (
        (start_idx + FALLBACK_WINDOW).min(lines.len().saturating_sub(1)),
        EXTENT_WINDOW,
    )
}

/// A bounded extraction result: the returned range, its source text, and the
/// extent strategy that proved (or failed to prove) the body's end.
struct ExtractedBody {
    /// 1-based start line actually returned. Python decorator stacks walk
    /// upward from the `def`/`class`, so this can be above `start_idx`.
    start_line: usize,
    /// 1-based inclusive end line actually returned (post-cap).
    end_line: usize,
    source: String,
    /// True when capped below the resolved extent OR the extent is an
    /// unproven `window` — either way the caller does not hold a provably
    /// complete body.
    truncated: bool,
    total_lines: usize,
    extent: &'static str,
}

/// Extract a bounded body starting at `start_idx` (0-based) from `lines`.
///
/// Extent strategies, in order: Python `def`/`class` indentation block
/// (including a contiguous `@decorator` stack above the opener),
/// assignment-opened `(`/`[` collection balancing, complete single-line
/// statement, brace balancing, and finally a fixed window when nothing can be
/// proven. Always returns at most `line_cap` lines.
///
/// `language` is the lowercase extension tag from [`language_of`]; it selects
/// quote semantics (Rust `'` is a lifetime/label/char-literal, not a general
/// string quote) and comment syntax.
fn extract_body(
    lines: &[&str],
    start_idx: usize,
    line_cap: usize,
    language: &str,
) -> ExtractedBody {
    // A Python decorator is part of the definition. Resolve the indent block
    // from the `def`/`class`, then include the contiguous `@` stack above it.
    let (anchor_idx, source_start) = if is_python_family(language) {
        match python_def_index(lines, start_idx) {
            Some(def_idx) => (def_idx, decorator_source_start(lines, def_idx)),
            None => (start_idx, start_idx),
        }
    } else {
        (start_idx, start_idx)
    };
    let (end_idx, extent) = resolve_extent(lines, anchor_idx, language);
    let closed = extent != EXTENT_WINDOW;

    let total_lines = end_idx.saturating_sub(source_start) + 1;
    let capped_end_idx = source_start
        .saturating_add(line_cap.saturating_sub(1))
        .min(end_idx);
    let truncated = capped_end_idx < end_idx || !closed;

    let source = lines[source_start..=capped_end_idx].join("\n");
    ExtractedBody {
        start_line: source_start + 1,
        end_line: capped_end_idx + 1,
        source,
        truncated,
        total_lines,
        extent,
    }
}

/// Retrieve bounded source bodies for `symbol` using the cached snapshot to
/// locate definitions, then reading source files directly from disk.
///
/// `line_cap` of `None` does not limit source lines.
/// Read a source file referenced by a snapshot match.
///
/// Snapshot file paths are project-root-relative, so a bare `read_to_string`
/// only succeeds when the process cwd happens to be the project root — which is
/// NOT guaranteed for the LSP server (it can be spawned with any cwd). Try the
/// Absolute paths are read directly. Relative paths MUST resolve against the
/// snapshot roots before any cwd fallback: an MCP/LSP server commonly runs from
/// its own checkout, where a coincidentally named `src/lib.rs` would otherwise
/// return valid-looking source from the wrong repository.
pub(crate) fn read_source(snapshot: &Snapshot, file: &str) -> Option<String> {
    std::fs::read_to_string(source_path(snapshot, file)?).ok()
}

fn source_path(snapshot: &Snapshot, file: &str) -> Option<std::path::PathBuf> {
    source_path_in(&snapshot.metadata.roots, file)
}

/// [`source_path`] over an explicit root list, so a caller-supplied checkout
/// can be searched first without cloning the snapshot to carry it.
fn source_path_in(roots: &[String], file: &str) -> Option<std::path::PathBuf> {
    let path = std::path::Path::new(file);
    if path.is_absolute() {
        return path.canonicalize().ok();
    }
    for root in roots {
        if let Ok(source) = crate::fs_utils::SanitizedPath::within(
            std::path::Path::new(root),
            &std::path::Path::new(root).join(path),
        ) {
            return Some(source.as_path().to_path_buf());
        }
    }
    // A missing file in an authoritative root must never fall back to a
    // coincidentally named file in the server's own checkout.
    if roots.is_empty() {
        path.canonicalize().ok()
    } else {
        None
    }
}

/// True when `file` is the filter path or ends with `/<filter>` (so
/// `crate/src/a.rs` matches `src/a.rs` but `crate/miscsrc/a.rs` does not).
/// Shared by the `path::symbol` qualifier, `--file`, and the candidate
/// pre-filter, so all three agree on what a file filter means.
fn file_matches_filter(file: &str, filter: &str) -> bool {
    let filter_norm = filter.replace('\\', "/");
    let clean = filter_norm.strip_prefix('/').unwrap_or(&filter_norm);
    let file_norm = file.replace('\\', "/");
    file_norm == clean || file_norm.ends_with(&format!("/{clean}"))
}

/// Split a file-qualified symbol like `src/a.rs::helper` into `(Some("src/a.rs"), "helper")`.
///
/// Distinguishes file qualification from Rust `Type::method` by checking if the prefix
/// contains path delimiters (`/`, `\`), a file extension (`.`), or matches an indexed file path.
fn split_file_qualified_symbol<'a>(
    symbol: &'a str,
    snapshot: &Snapshot,
) -> (Option<&'a str>, &'a str) {
    if let Some((prefix, rest)) = symbol.split_once("::") {
        let prefix = prefix.trim();
        let rest = rest.trim();
        if !prefix.is_empty()
            && !rest.is_empty()
            && (prefix.contains('/')
                || prefix.contains('\\')
                || prefix.contains('.')
                || snapshot.files.iter().any(|f| {
                    let fp = f.path.replace('\\', "/");
                    let p = prefix.replace('\\', "/");
                    fp == p || fp.ends_with(&format!("/{p}"))
                }))
        {
            return (Some(prefix), rest);
        }
    }
    (None, symbol)
}

/// 1-based end line of a proven body starting at `start_line`.
/// `None` when no brace, indent, or single-line strategy can close the body.
/// A fixed window is not a container.
///
/// Takes the file already split into lines: callers bind every symbol of a
/// file, and splitting the source once per symbol made span binding cost
/// symbols × lines (33 s for one `loct occurrences` on a 33k-line file).
pub(crate) fn proven_body_end_line(
    lines: &[&str],
    start_line: usize,
    language: &str,
) -> Option<usize> {
    if start_line == 0 {
        return None;
    }
    let start_idx = start_line - 1;
    if start_idx >= lines.len() {
        return None;
    }
    let (end_idx, strategy) = resolve_extent(lines, start_idx, language);
    if strategy == EXTENT_WINDOW {
        return None;
    }
    Some(end_idx + 1)
}

pub fn query_symbol_body(snapshot: &Snapshot, symbol: &str, line_cap: Option<usize>) -> BodyResult {
    query_symbol_body_impl(snapshot, None, symbol, line_cap, None)
}

/// Single body engine behind [`query_symbol_body`] and [`query_symbol_body_in`].
///
/// `root` is searched before the snapshot's own roots and is carried as a
/// borrowed value: the snapshot itself is never cloned (a 6k-file snapshot
/// clone cost seconds per `loct body`). `file_filter` (the CLI `--file` flag)
/// is applied to candidates BEFORE any source read or re-parse, together with
/// a `path::symbol` qualifier.
fn query_symbol_body_impl(
    snapshot: &Snapshot,
    root: Option<&std::path::Path>,
    symbol: &str,
    line_cap: Option<usize>,
    file_filter: Option<&str>,
) -> BodyResult {
    let (file_qualifier, target_symbol) = split_file_qualified_symbol(symbol, snapshot);
    let file_filter = file_filter.filter(|filter| !filter.is_empty());
    let line_cap = line_cap.map(|cap| cap.max(1));
    let cap = line_cap.unwrap_or(usize::MAX);

    // Roots in lookup order: the caller-supplied checkout first, then the
    // snapshot's own. Mirrors what prepending to a cloned snapshot used to do.
    let mut roots: Vec<String> = snapshot.metadata.roots.clone();
    if let Some(root) = root {
        let root_text = root.to_string_lossy().into_owned();
        if !roots.iter().any(|existing| existing == &root_text) {
            roots.insert(0, root_text);
        }
    }

    // Probe the index first. The member walk (struct fields, constants, enum
    // variants) reads every snapshot file whose grammar has a member pattern,
    // so it only runs when the index itself resolved nothing.
    let probe = query_where_symbol_with(snapshot, target_symbol, MemberWalk::Skip);
    let member_walk = if probe.results.is_empty() {
        roots
            .first()
            .map_or(MemberWalk::Snapshot, |root| MemberWalk::Root(root.as_str()))
    } else {
        MemberWalk::Skip
    };
    let indexed = if member_walk == MemberWalk::Skip {
        probe
    } else {
        query_where_symbol_with(snapshot, target_symbol, member_walk)
    };
    // The snapshot locates candidate files, not live line numbers. Reuse the
    // scanner on each candidate's current bytes before extracting a body.
    // This protects cached MCP/LSP snapshots and edits racing CLI acquisition.
    let mut current = Snapshot::new(roots.clone());
    let mut sources = std::collections::HashMap::new();
    for candidate in &indexed.results {
        if sources.contains_key(&candidate.file) {
            continue;
        }
        if file_qualifier.is_some_and(|needle| !file_matches_filter(&candidate.file, needle))
            || file_filter.is_some_and(|needle| !file_matches_filter(&candidate.file, needle))
        {
            continue;
        }
        let Some(path) = source_path_in(&roots, &candidate.file) else {
            continue;
        };
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };
        let root = roots
            .iter()
            .map(std::path::PathBuf::from)
            .filter_map(|root| root.canonicalize().ok())
            .find(|root| path.starts_with(root))
            .or_else(|| path.parent().map(std::path::Path::to_path_buf));
        let Some(root) = root else {
            continue;
        };
        let context = crate::analyzer::scan::AnalyzeContext {
            root_canon: &root,
            extensions: None,
            ts_resolver: None,
            py_roots: &[],
            py_stdlib: &std::collections::HashSet::new(),
            symbol: None,
            custom_command_macros: &[],
            command_cfg: &crate::analyzer::ast_js::CommandDetectionConfig::default(),
        };
        let Ok(mut analysis) = crate::analyzer::scan::analyze_source(path, &content, &context)
        else {
            continue;
        };
        analysis.path = candidate.file.clone();
        if let Some(fragment) = &mut analysis.symbol_fragment {
            // Keep paths in the same coordinate space as the caller's snapshot.
            for node in &mut fragment.symbols {
                node.file = Some(candidate.file.clone().into());
            }
            current
                .symbol_graph
                .get_or_insert_with(Default::default)
                .symbols
                .extend(fragment.symbols.iter().cloned());
        }
        current.files.push(analysis);
        sources.insert(candidate.file.clone(), content);
    }
    let where_result = query_where_symbol_with(&current, target_symbol, member_walk);
    let declarations = module_declarations(snapshot, target_symbol);
    let current_declarations = module_declarations(&current, target_symbol);
    let declaration_sites: std::collections::HashSet<(&str, Option<usize>)> = current_declarations
        .iter()
        .map(|d| (d.declared_in.as_str(), d.line))
        .collect();

    let mut bodies = Vec::new();
    let mut seen: std::collections::HashSet<(String, usize)> = std::collections::HashSet::new();

    for m in &where_result.results {
        if let Some(file_needle) = file_qualifier
            && !file_matches_filter(&m.file, file_needle)
        {
            continue;
        }
        // `pub mod health_score;` is a complete one-line statement, so the
        // extractor would happily return it as a "body". That answers a
        // question nobody asked — the module declaration belongs in the
        // redirect below, which names the symbols that do have bodies.
        if declaration_sites.contains(&(m.file.as_str(), m.line)) {
            continue;
        }
        // We need a concrete line to anchor body extraction.
        let Some(line) = m.line else { continue };
        if line == 0 {
            continue;
        }
        let key = (m.file.clone(), line);
        if !seen.insert(key) {
            continue;
        }

        let Some(content) = sources.get(&m.file) else {
            continue;
        };
        let lines: Vec<&str> = content.lines().collect();
        let start_idx = line - 1;
        if start_idx >= lines.len() {
            continue;
        }

        let language = language_of(&m.file);
        let extracted = extract_body(&lines, start_idx, cap, &language);

        bodies.push(SymbolBody {
            symbol: symbol.to_string(),
            file: m.file.clone(),
            start_line: extracted.start_line,
            end_line: extracted.end_line,
            language,
            source: extracted.source,
            truncated: extracted.truncated,
            total_lines: extracted.total_lines,
            line_cap,
            extent: extracted.extent.to_string(),
            read_limit: None,
        });
    }

    let declarations = if let Some(file_needle) = file_qualifier {
        let needle_norm = file_needle.replace('\\', "/");
        let clean_needle = needle_norm.strip_prefix('/').unwrap_or(&needle_norm);
        let suffix = format!("/{clean_needle}");
        declarations
            .into_iter()
            .filter(|d| {
                let df = d.declared_in.replace('\\', "/");
                df == clean_needle || df.ends_with(&suffix)
            })
            .collect()
    } else {
        declarations
    };

    let module_redirect = build_module_redirect(snapshot, target_symbol, declarations);

    BodyResult {
        symbol: symbol.to_string(),
        bodies,
        module_redirect,
    }
}

/// Like [`query_symbol_body`], but relative snapshot paths resolve against
/// `root` even when that directory is not the process cwd and is absent from
/// the snapshot's own roots.
///
/// The three-argument function stays the stable entry for LSP and MCP. This
/// wrapper only prepends `root` and delegates.
pub fn query_symbol_body_in(
    root: &std::path::Path,
    snapshot: &Snapshot,
    symbol: &str,
    line_cap: Option<usize>,
) -> BodyResult {
    query_symbol_body_impl(snapshot, Some(root), symbol, line_cap, None)
}

/// [`query_symbol_body_in`] with the CLI `--file` filter applied to candidate
/// files before they are read or re-parsed. The returned bodies are already
/// filtered; no second `filtered_to_file` pass is needed.
pub fn query_symbol_body_in_file(
    root: &std::path::Path,
    snapshot: &Snapshot,
    symbol: &str,
    line_cap: Option<usize>,
    file_filter: Option<&str>,
) -> BodyResult {
    query_symbol_body_impl(snapshot, Some(root), symbol, line_cap, file_filter)
}

/// Assemble the module redirect for `symbol`, or `None` when the name is not a
/// declared module.
///
/// The symbol list is the module file's own exports — exact truth, not a
/// guess. Fuzzy suggestions come from the shared engine
/// ([`literal_fuzzy_suggestions`]), which is what already produces
/// `fuzzy_suggestions` in `find --json`; the scoring lives in exactly one
/// place, this surface only carries it.
fn build_module_redirect(
    snapshot: &Snapshot,
    symbol: &str,
    declarations: Vec<ModuleDeclaration>,
) -> Option<ModuleRedirect> {
    if declarations.is_empty() {
        return None;
    }

    let module_files: Vec<&str> = declarations
        .iter()
        .filter_map(|d| d.module_file.as_deref())
        .collect();
    let mut symbols: Vec<ModuleSymbol> = Vec::new();
    for file in &snapshot.files {
        if !module_files.contains(&file.path.as_str()) {
            continue;
        }
        for export in &file.exports {
            // Re-exports have no line and no body here — they point elsewhere,
            // and pointing at a pointer is how this dead end started.
            if export.line.is_none() {
                continue;
            }
            symbols.push(ModuleSymbol {
                name: export.name.clone(),
                kind: export.kind.clone(),
                file: file.path.clone(),
                line: export.line,
            });
        }
    }
    symbols.sort_by(|a, b| a.file.cmp(&b.file).then(a.line.cmp(&b.line)));

    let suggestions: Vec<BodySuggestion> = literal_fuzzy_suggestions(symbol, &snapshot.files)
        .into_iter()
        .filter(|s| s.symbol != symbol)
        .take(MODULE_REDIRECT_SUGGESTION_CAP)
        .map(|s| BodySuggestion {
            symbol: s.symbol,
            file: s.file,
            line: s.line,
            score: s.score,
            source: s.source.to_string(),
        })
        .collect();

    Some(ModuleRedirect {
        module: symbol.to_string(),
        declarations,
        symbols,
        suggestions,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::query_where_symbol;

    #[test]
    fn return_type_object_is_not_the_function_body() {
        let inline = "export function getSafeAreaInsets(): { top: number; right: number } {\n  const raw = window.getComputedStyle(document.documentElement);\n  return raw;\n}\n";
        let lines: Vec<&str> = inline.lines().collect();
        let (end, strategy) = resolve_extent(&lines, 0, "ts");
        assert_eq!(strategy, EXTENT_BRACE);
        assert_eq!(
            end, 3,
            "inline return type must not end the body on the signature"
        );

        let multi = "export function createRafScheduler(): {\n  schedule: (cb: () => void) => void\n} {\n  let handle = 0;\n  return handle;\n}\nexport const next = 1;\n";
        let lines: Vec<&str> = multi.lines().collect();
        let (end, strategy) = resolve_extent(&lines, 0, "ts");
        assert_eq!(strategy, EXTENT_BRACE);
        assert_eq!(end, 5, "multiline return type must include the real body");

        let same_line = "function createLibraxisProvider(options={}) {\n  return options;\n}\n";
        let lines: Vec<&str> = same_line.lines().collect();
        let (end, strategy) = resolve_extent(&lines, 0, "js");
        assert_eq!(strategy, EXTENT_BRACE);
        assert_eq!(end, 2);

        let rust = "fn run() {\n    let value = 1;\n}\n";
        let lines: Vec<&str> = rust.lines().collect();
        let (end, strategy) = resolve_extent(&lines, 0, "rs");
        assert_eq!(strategy, EXTENT_BRACE);
        assert_eq!(end, 2);
    }

    /// rustfmt ends a multi-line `where` clause with a trailing comma and puts
    /// the body `{` on its own line. That `{` is the body, not a type object:
    /// Rust has no structural type literals. Shape from codescribe
    /// `app/controller/mod.rs::process_terminal_stop_error`, where the body
    /// used to run on into the next method while reporting `brace`/complete.
    #[test]
    fn rust_where_clause_trailing_comma_opens_the_body() {
        let src = "    async fn process<F, Fut>(\n        &self,\n        deliver: F,\n    ) -> Result<Outcome>\n    where\n        F: FnOnce(String) -> Fut,\n        Fut: std::future::Future<Output = Result<Delivery>>,\n    {\n        let bus = self.bus.read().await.clone();\n        if bus.as_ref().is_none_or(|bus| {\n            !bus.matches()\n        }) {\n            return Err(anyhow::anyhow!(\"no document\"));\n        }\n        Ok(Outcome::default())\n    }\n\n    async fn record(&self, value: Delivery) {\n        *self.value.write().await = value;\n    }\n";
        let lines: Vec<&str> = src.lines().collect();
        let (end, strategy) = resolve_extent(&lines, 0, "rs");
        assert_eq!(strategy, EXTENT_BRACE);
        assert_eq!(
            end, 15,
            "the body must close on its own `}}`, not on the next method's"
        );

        // A const-generic block inside generic arguments is part of the
        // signature; the body is the brace after the closing `>`.
        let const_generic =
            "fn sized() -> Buffer<u8, { 4 + 4 }> {\n    Buffer::new()\n}\nfn next() {}\n";
        let lines: Vec<&str> = const_generic.lines().collect();
        let (end, strategy) = resolve_extent(&lines, 0, "rs");
        assert_eq!(strategy, EXTENT_BRACE);
        assert_eq!(end, 2);

        // `->` inside a where-clause bound must not unbalance generic depth.
        let fn_bound =
            "fn apply<F>(f: F) -> u8\nwhere\n    F: Fn(u8) -> u8,\n{\n    f(1)\n}\nfn after() {}\n";
        let lines: Vec<&str> = fn_bound.lines().collect();
        let (end, strategy) = resolve_extent(&lines, 0, "rs");
        assert_eq!(strategy, EXTENT_BRACE);
        assert_eq!(end, 5);

        // `->` inside generic arguments keeps the angle open, so the const
        // block after it is still part of the signature.
        let arrow_in_generic =
            "fn pick() -> Table<fn() -> u8, { 3 }> {\n    Table::new()\n}\nfn later() {}\n";
        let lines: Vec<&str> = arrow_in_generic.lines().collect();
        let (end, strategy) = resolve_extent(&lines, 0, "rs");
        assert_eq!(strategy, EXTENT_BRACE);
        assert_eq!(end, 2);

        // An array-length block in the return type is not the body either.
        let array_len = "fn table() -> [u8; { 2 * 2 }] {\n    [0; 4]\n}\nfn other() {}\n";
        let lines: Vec<&str> = array_len.lines().collect();
        let (end, strategy) = resolve_extent(&lines, 0, "rs");
        assert_eq!(strategy, EXTENT_BRACE);
        assert_eq!(end, 2);
    }

    /// Build a snapshot in which `analyzer/mod.rs` really declares
    /// `pub mod health_score;` (parsed by the production Rust analyzer, not a
    /// hand-written fixture) and `analyzer/health_score.rs` exports the
    /// symbols that actually have bodies.
    fn module_snapshot() -> Snapshot {
        use crate::types::{ExportSymbol, FileAnalysis};

        fn export(name: &str, kind: &str, line: Option<usize>) -> ExportSymbol {
            ExportSymbol {
                name: name.to_string(),
                kind: kind.to_string(),
                export_type: "named".to_string(),
                line,
                params: Vec::new(),
                symbol_id: Default::default(),
                access: String::new(),
            }
        }

        let decl_src = "//! analyzer\npub mod graph;\npub mod health_score;\npub mod html;\n";
        let mut decl = crate::analyzer::rust::analyze_rust_file(
            decl_src,
            "src/analyzer/mod.rs".to_string(),
            &[],
        );
        // Path resolution happens in the scan phase; the analyzer only records
        // the declaration itself.
        for import in &mut decl.imports {
            if import.is_mod_declaration && import.symbols.iter().any(|s| s.name == "health_score")
            {
                import.resolved_path = Some("src/analyzer/health_score.rs".to_string());
            }
        }

        let mut module_file = FileAnalysis::new("src/analyzer/health_score.rs".to_string());
        module_file.exports = vec![
            export("CERTAIN_WEIGHT", "decl", Some(33)),
            export("HealthScore", "struct", Some(101)),
            export("calculate_health_score", "function", Some(178)),
            // Re-exports point elsewhere and carry no line: they must not be
            // offered as "symbols in this module that have bodies".
            export("ReExported", "reexport", None),
        ];

        let mut snapshot = Snapshot::new(vec![".".to_string()]);
        snapshot.files = vec![decl, module_file];
        snapshot
    }

    #[test]
    fn body_module_name_redirects_to_module_symbols() {
        let snapshot = module_snapshot();
        let result = query_symbol_body(&snapshot, "health_score", None);

        // A `mod x;` line is a complete single-line statement, so without the
        // redirect the extractor would hand back the declaration itself as a
        // "body" — an answer to a question nobody asked.
        assert!(
            result.bodies.is_empty(),
            "module declaration must not be returned as a body: {:?}",
            result.bodies
        );

        let redirect = result
            .module_redirect
            .expect("module name must produce a redirect, not a dead end");
        assert_eq!(redirect.module, "health_score");
        assert_eq!(redirect.declarations.len(), 1);
        let decl = &redirect.declarations[0];
        assert_eq!(decl.declared_in, "src/analyzer/mod.rs");
        assert_eq!(
            decl.line,
            Some(3),
            "the declaration site needs a line, not just a file"
        );
        assert_eq!(
            decl.module_file.as_deref(),
            Some("src/analyzer/health_score.rs")
        );

        let names: Vec<&str> = redirect.symbols.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"calculate_health_score"), "{names:?}");
        assert!(names.contains(&"HealthScore"), "{names:?}");
        assert!(
            !names.contains(&"ReExported"),
            "line-less re-exports are pointers, not bodies: {names:?}"
        );
    }

    #[test]
    fn body_module_redirect_carries_fuzzy_suggestions() {
        let snapshot = module_snapshot();
        let redirect = query_symbol_body(&snapshot, "health_score", None)
            .module_redirect
            .expect("redirect");
        let suggested: Vec<&str> = redirect
            .suggestions
            .iter()
            .map(|s| s.symbol.as_str())
            .collect();
        assert!(
            suggested.contains(&"HealthScore"),
            "the fuzzy hit `find --json` already knows must surface here: {suggested:?}"
        );
        assert!(
            redirect.suggestions.iter().all(|s| s.source == "fuzzy"),
            "suggestions must stay labelled as suggestions, not evidence"
        );
    }

    #[test]
    fn body_module_where_symbol_locates_the_declaration() {
        let snapshot = module_snapshot();
        let result = query_where_symbol(&snapshot, "health_score");
        assert_eq!(
            result.results.len(),
            1,
            "where-symbol must answer for a module name: {:?}",
            result.results
        );
        let m = &result.results[0];
        assert_eq!(m.file, "src/analyzer/mod.rs");
        assert_eq!(m.line, Some(3));
        assert!(
            m.context
                .as_deref()
                .unwrap_or_default()
                .contains("module declaration"),
            "the answer must say WHAT it found: {:?}",
            m.context
        );
    }

    #[test]
    fn body_module_redirect_absent_for_ordinary_symbols() {
        let snapshot = module_snapshot();
        let result = query_symbol_body(&snapshot, "calculate_health_score", None);
        assert!(
            result.module_redirect.is_none(),
            "only module names get a module redirect"
        );
    }

    #[test]
    fn test_language_of() {
        assert_eq!(language_of("src/foo.rs"), "rs");
        assert_eq!(language_of("a/b/Thing.TSX"), "tsx");
        assert_eq!(language_of("Makefile"), "unknown");
    }

    #[test]
    fn test_extract_rust_twelve_line_signature_is_brace_not_neighbor() {
        // The `{` sits past the old 10-line lookahead. The body must close on
        // this function and must not swallow `neighbor`.
        let src = "\
pub fn long_signature(
    a01: i32,
    a02: i32,
    a03: i32,
    a04: i32,
    a05: i32,
    a06: i32,
    a07: i32,
    a08: i32,
    a09: i32,
    a10: i32,
    a11: i32,
    a12: i32,
) {
    let marker = 0x_body_ok;
    marker
}

pub fn neighbor() { let other = 1; other }
";
        let lines: Vec<&str> = src.lines().collect();
        let b = extract_body(&lines, 0, 200, "rs");
        assert_eq!(b.extent, EXTENT_BRACE);
        assert!(
            b.source.contains("0x_body_ok"),
            "body marker missing: {}",
            b.source
        );
        assert!(
            !b.source.contains("neighbor"),
            "neighbor was swallowed: {}",
            b.source
        );
        assert!(!b.truncated);
    }

    #[test]
    fn test_extract_ignores_brace_inside_parameter_list() {
        // `{` inside the parameter list is not the body opener.
        let src = "\
fn wrapped(
    extra: { not_body: i32 },
    a01: i32,
) {
    let marker = 0x_body_ok;
    marker
}

pub fn neighbor() { let other = 1; other }
";
        let lines: Vec<&str> = src.lines().collect();
        let b = extract_body(&lines, 0, 200, "rs");
        assert_eq!(b.extent, EXTENT_BRACE);
        assert!(
            b.source.contains("0x_body_ok"),
            "body marker missing: {}",
            b.source
        );
        assert!(
            !b.source.contains("neighbor"),
            "neighbor was swallowed: {}",
            b.source
        );
    }

    #[test]
    fn test_extract_brace_balanced() {
        let src =
            "fn outer() {\n    let x = 1;\n    if x > 0 {\n        return;\n    }\n}\ntrailing";
        let lines: Vec<&str> = src.lines().collect();
        let b = extract_body(&lines, 0, 200, "rs");
        assert_eq!(b.end_line, 6, "closing brace is on line 6");
        assert!(b.source.contains("fn outer()"));
        assert!(b.source.ends_with("}"));
        assert!(!b.source.contains("trailing"));
        assert!(!b.truncated);
        assert_eq!(b.total_lines, 6);
        assert_eq!(b.extent, EXTENT_BRACE);
    }

    #[test]
    fn test_extract_respects_cap() {
        let src = "fn big() {\n  a;\n  b;\n  c;\n  d;\n}";
        let lines: Vec<&str> = src.lines().collect();
        let b = extract_body(&lines, 0, 3, "rs");
        assert!(b.truncated);
        assert_eq!(b.total_lines, 6);
        assert_eq!(b.source.lines().count(), 3);
    }

    #[test]
    fn test_extract_stops_at_boundary_despite_char_escape_literal() {
        // Regression: `'\\'` used to leave the scanner permanently
        // "in string", swallowing every brace after it and overshooting
        // into sibling methods (loct body resolve_file_in_snapshot bug).
        let src = "    fn normalize(&self, raw: &str) -> String {\n        raw.replace('\\\\', \"/\").to_string()\n    }\n\n    fn sibling(&self) {\n        println!(\"sibling\");\n    }";
        let lines: Vec<&str> = src.lines().collect();
        let b = extract_body(&lines, 0, 200, "rs");
        assert_eq!(b.end_line, 3, "body must close at the method's own brace");
        assert_eq!(b.total_lines, 3);
        assert!(!b.truncated);
        assert!(
            !b.source.contains("sibling"),
            "must not overshoot into sibling"
        );
    }

    #[test]
    fn test_extract_rust_lifetime_and_label_not_string_openers() {
        let src = "fn pick<'a>(&'a self, raw: &'a str) -> &'a str {\n    'outer: loop {\n        break 'outer;\n    }\n    raw\n}\nfn after() {}";
        let lines: Vec<&str> = src.lines().collect();
        let b = extract_body(&lines, 0, 200, "rs");
        assert_eq!(b.end_line, 6, "lifetimes/labels must not derail brace scan");
        assert_eq!(b.total_lines, 6);
        assert!(!b.truncated);
        assert!(!b.source.contains("fn after"));
    }

    #[test]
    fn test_extract_ignores_braces_in_line_comments() {
        let src = "fn doc() {\n    // unmatched { in a comment\n    let x = 1;\n}\nfn next() {}";
        let lines: Vec<&str> = src.lines().collect();
        let b = extract_body(&lines, 0, 200, "rs");
        assert_eq!(b.end_line, 4);
        assert!(!b.source.contains("fn next"));
    }

    #[test]
    fn block_comment_braces_in_a_signature_are_not_the_body() {
        let inside = "fn foo(\n    /* { */\n    x: i32,\n) -> i32 {\n    x\n}\nfn next() {}\n";
        let lines: Vec<&str> = inside.lines().collect();
        let b = extract_body(&lines, 0, 200, "rs");
        assert_eq!(b.extent, EXTENT_BRACE);
        assert!(b.source.contains(") -> i32 {\n    x\n}"), "{}", b.source);
        assert!(!b.source.contains("fn next"), "{}", b.source);

        let outside = "fn foo() /* { */ -> i32 {\n    let marker = 1;\n}\nfn next() {}\n";
        let lines: Vec<&str> = outside.lines().collect();
        let b = extract_body(&lines, 0, 200, "rs");
        assert!(b.source.contains("marker"), "{}", b.source);
        assert!(!b.source.contains("fn next"), "{}", b.source);

        let spanning =
            "fn foo() /* {\n    hidden { }\n*/ -> i32 {\n    let marker = 1;\n}\nfn next() {}\n";
        let lines: Vec<&str> = spanning.lines().collect();
        let b = extract_body(&lines, 0, 200, "rs");
        assert!(b.source.contains("marker"), "{}", b.source);
        assert!(!b.source.contains("fn next"), "{}", b.source);

        let quoted = "fn f() {\n    let s = \"/* { */\";\n    let x = 1;\n}\nfn next() {}\n";
        let lines: Vec<&str> = quoted.lines().collect();
        let b = extract_body(&lines, 0, 200, "rs");
        assert!(b.source.contains("let x = 1"), "{}", b.source);
        assert!(!b.source.contains("fn next"), "{}", b.source);
    }

    #[test]
    fn typescript_generic_constraint_object_is_not_the_arrow_body() {
        let src = "const f = <T extends {}>(x: T) => {\n  return x;\n};\nconst next = 1;\n";
        let lines: Vec<&str> = src.lines().collect();
        let b = extract_body(&lines, 0, 200, "ts");
        assert_eq!(b.extent, EXTENT_BRACE);
        assert!(b.source.contains("return x"), "{}", b.source);
        assert!(!b.source.contains("const next"), "{}", b.source);
    }

    #[test]
    fn js_default_param_object_is_not_the_function_body() {
        let src = "function create(options = {}) {\n  return options;\n}\nfunction next() { return 1; }\n";
        let lines: Vec<&str> = src.lines().collect();
        let b = extract_body(&lines, 0, 200, "js");
        assert_eq!(b.extent, EXTENT_BRACE);
        assert!(b.source.contains("return options"), "{}", b.source);
        assert!(!b.source.contains("function next"), "{}", b.source);
    }

    #[test]
    fn braces_inside_template_literals_do_not_close_the_body() {
        let src = "function f() {\n  const s = `brace } still {`;\n  const t = \"brace } still\";\n  return s;\n}\nconst after = 1;\n";
        let lines: Vec<&str> = src.lines().collect();
        let b = extract_body(&lines, 0, 200, "js");
        assert_eq!(b.extent, EXTENT_BRACE);
        assert!(b.source.contains("return s"), "{}", b.source);
        assert!(!b.source.contains("const after"), "{}", b.source);
    }

    #[test]
    fn python_decorator_stack_is_part_of_the_def_body() {
        let src = "@contextmanager\ndef session():\n    yield 1\n\ndef other():\n    return 0\n";
        let lines: Vec<&str> = src.lines().collect();
        let from_def = extract_body(&lines, 1, 200, "py");
        assert_eq!(from_def.start_line, 1);
        assert_eq!(from_def.extent, EXTENT_INDENT);
        assert!(
            from_def.source.starts_with("@contextmanager"),
            "{}",
            from_def.source
        );
        assert!(from_def.source.contains("yield 1"), "{}", from_def.source);
        assert!(
            !from_def.source.contains("def other"),
            "{}",
            from_def.source
        );

        let from_decorator = extract_body(&lines, 0, 200, "py");
        assert_eq!(from_decorator.source, from_def.source);
        assert_eq!(from_decorator.start_line, from_def.start_line);
    }

    #[test]
    fn test_extract_js_single_quote_string_still_shields_braces() {
        let src = "function f() {\n  const s = '}';\n  return s;\n}\nconst after = 1;";
        let lines: Vec<&str> = src.lines().collect();
        let b = extract_body(&lines, 0, 200, "js");
        assert_eq!(
            b.end_line, 4,
            "JS '}}' string literal must not close the fn"
        );
        assert!(!b.source.contains("after"));
    }

    #[test]
    fn test_extract_balances_assignment_collection_not_fixed_window() {
        // Hak (private contributor feedback (not exported), 2026-06-15): a module-level tuple/list/dict const
        // has no `{` fn-body brace, so it fell into the fixed 40-line window and
        // over-captured trailing code. An assignment that opens `(`/`[`/`{` should
        // balance that bracket and stop at its close.
        let src =
            "FRAMEWORK_LAUNCHER_MARKERS = (\n    \"a\",\n    \"b\",\n)\n\nOTHER = 1\nmore = 2";
        let lines: Vec<&str> = src.lines().collect();
        let b = extract_body(&lines, 0, 200, "py");
        assert_eq!(b.end_line, 4, "tuple closes on line 4 (the `)`)");
        assert_eq!(b.total_lines, 4);
        assert!(!b.truncated);
        assert!(b.source.contains("FRAMEWORK_LAUNCHER_MARKERS"));
        assert!(b.source.trim_end().ends_with(')'));
        assert!(
            !b.source.contains("OTHER"),
            "must not overshoot past the tuple"
        );
        assert_eq!(b.extent, EXTENT_BRACKET);
    }

    #[test]
    fn test_extract_def_paren_is_not_treated_as_assignment_collection() {
        // Guard: a `def f(...):` signature paren must NOT trigger bracket
        // balancing (it is not an assignment); the indent extent owns defs.
        let src = "def thing(a, b):\n    return a + b\n    # trailing";
        let lines: Vec<&str> = src.lines().collect();
        let b = extract_body(&lines, 0, 200, "py");
        assert!(b.source.contains("def thing(a, b):"));
        assert!(
            b.source.contains("return a + b"),
            "def body must still be captured, not just the signature"
        );
        assert_eq!(b.extent, EXTENT_INDENT);
        assert!(!b.truncated, "a closed indent block is not truncated");
    }

    // ── AST-extent controls (audit class B / MATRIX LCT-B*) ──────────────

    #[test]
    fn test_extract_python_def_indent_extent_excludes_siblings() {
        let src =
            "def first():\n    x = 1\n    if x:\n        return x\n\ndef second():\n    return 2";
        let lines: Vec<&str> = src.lines().collect();
        let b = extract_body(&lines, 0, 200, "py");
        assert_eq!(b.end_line, 4, "block ends at its last statement line");
        assert_eq!(b.total_lines, 4);
        assert_eq!(b.extent, EXTENT_INDENT);
        assert!(
            !b.truncated,
            "closed indent block must not claim truncation"
        );
        assert!(b.source.contains("return x"), "closing boundary included");
        assert!(!b.source.contains("second"), "must not leak into sibling");
    }

    #[test]
    fn test_extract_python_class_block_extent() {
        let src = "class Thing:\n    A = 1\n\n    def method(self):\n        return self.A\n\nTRAILING = 1";
        let lines: Vec<&str> = src.lines().collect();
        let b = extract_body(&lines, 0, 200, "py");
        assert_eq!(b.end_line, 5, "class body ends at the method's return");
        assert_eq!(b.extent, EXTENT_INDENT);
        assert!(!b.truncated);
        assert!(b.source.contains("return self.A"));
        assert!(!b.source.contains("TRAILING"));
    }

    #[test]
    fn test_extract_python_multiline_signature_def() {
        let src = "def build(\n    a,\n    b,\n):\n    return a + b\n\ndef other():\n    pass";
        let lines: Vec<&str> = src.lines().collect();
        let b = extract_body(&lines, 0, 200, "py");
        assert_eq!(b.end_line, 5, "body ends after the return, not the `):`");
        assert_eq!(b.extent, EXTENT_INDENT);
        assert!(!b.truncated);
        assert!(b.source.contains("return a + b"));
        assert!(!b.source.contains("other"));
    }

    #[test]
    fn test_extract_python_async_def_trims_trailing_comment_and_blank() {
        let src = "async def run():\n    await task()\n    # done\n\nafter = 1";
        let lines: Vec<&str> = src.lines().collect();
        let b = extract_body(&lines, 0, 200, "py");
        assert_eq!(b.end_line, 2, "block ends at last statement, ast-style");
        assert_eq!(b.extent, EXTENT_INDENT);
        assert!(!b.truncated);
        assert!(b.source.contains("await task()"));
        assert!(!b.source.contains("after"));
    }

    #[test]
    fn test_extract_python_def_default_tuple_param_stays_indent() {
        // A default arg `x=(1, 2)` must not be mistaken for an assignment
        // collection (which would cut the body at the signature paren).
        let src = "def f(x=(1, 2)):\n    return x\n\ny = 3";
        let lines: Vec<&str> = src.lines().collect();
        let b = extract_body(&lines, 0, 200, "py");
        assert_eq!(b.end_line, 2);
        assert_eq!(b.extent, EXTENT_INDENT);
        assert!(b.source.contains("return x"));
        assert!(!b.source.contains("y = 3"));
    }

    #[test]
    fn test_extract_unclosed_brace_is_window_and_truncated() {
        // Non-closure must never be a polished `truncated: false` zero.
        let src = "fn broken() {\n    let x = 1;";
        let lines: Vec<&str> = src.lines().collect();
        let b = extract_body(&lines, 0, 200, "rs");
        assert_eq!(b.extent, EXTENT_WINDOW);
        assert!(
            b.truncated,
            "an unbalanced brace body is incomplete and must say so"
        );
    }

    #[test]
    fn test_extract_unknown_language_window_is_truncated() {
        let src = "target: dep\n\tcommand\nother: dep2";
        let lines: Vec<&str> = src.lines().collect();
        let b = extract_body(&lines, 0, 200, "unknown");
        assert_eq!(b.extent, EXTENT_WINDOW);
        assert!(b.truncated, "window fallback is an unproven extent");
    }

    #[test]
    fn test_extract_rust_single_line_const_does_not_overshoot() {
        // Regression: a `;`-terminated const used to hit the brace lookahead,
        // balance the NEXT item's brace, and claim const + neighbor as one
        // closed body.
        let src = "pub const CAP: usize = 200;\n\npub fn later() {\n    body();\n}";
        let lines: Vec<&str> = src.lines().collect();
        let b = extract_body(&lines, 0, 200, "rs");
        assert_eq!(b.end_line, 1);
        assert_eq!(b.total_lines, 1);
        assert_eq!(b.extent, EXTENT_LINE);
        assert!(!b.truncated);
        assert!(!b.source.contains("later"));
    }

    #[test]
    fn test_extract_python_single_line_assignment_does_not_overshoot() {
        let src = "X = 1\n\ndef f():\n    d = {\"a\": 1}";
        let lines: Vec<&str> = src.lines().collect();
        let b = extract_body(&lines, 0, 200, "py");
        assert_eq!(b.end_line, 1);
        assert_eq!(b.extent, EXTENT_LINE);
        assert!(!b.truncated);
        assert!(!b.source.contains("def f"));
    }

    fn body_in(file: &str) -> SymbolBody {
        SymbolBody {
            symbol: "f".into(),
            file: file.into(),
            start_line: 1,
            end_line: 1,
            language: "rs".into(),
            source: "fn f() {}".into(),
            truncated: false,
            total_lines: 1,
            line_cap: None,
            extent: EXTENT_BRACE.into(),
            read_limit: None,
        }
    }

    #[test]
    fn monster_read_requires_choice_without_mutating_source() {
        let mut body = body_in("src/monster.rs");
        body.source = "x".repeat(MONSTER_LINE_BYTES);
        let original = body.source.clone();
        let error = apply_read_limits(std::slice::from_mut(&mut body), None, false)
            .expect_err("monster line requires explicit read choice");
        assert_eq!(error.code, "monster_line_requires_opt_in");
        assert_eq!(error.line_bytes, Some(MONSTER_LINE_BYTES));
        assert!(error.message.contains("--max-chars"));
        assert!(error.message.contains("--no-limit"));
        assert_eq!(body.source, original);
        apply_read_limits(std::slice::from_mut(&mut body), None, true)
            .expect("explicit unlimited read");
        assert_eq!(body.source, original);
        assert!(!body.truncated);
    }

    #[test]
    fn explicit_character_cap_is_unicode_safe_and_reports_exact_counts() {
        let mut body = body_in("src/unicode.rs");
        body.source = "ąβ🐉\nxyz".into();
        body.end_line = 2;
        apply_read_limits(std::slice::from_mut(&mut body), Some(3), false).expect("explicit cap");
        assert_eq!(body.source, "ąβ🐉");
        assert_eq!(body.end_line, 1);
        assert!(body.truncated);
        let limit = body.read_limit.expect("explicit read metadata");
        assert_eq!(limit.total_chars, 7);
        assert_eq!(limit.returned_chars, 3);
        assert_eq!(limit.max_chars, 3);
    }

    #[test]
    fn ordinary_reads_are_lossless_and_invalid_choices_are_rejected() {
        let mut body = body_in("src/a.rs");
        let original = body.source.clone();
        apply_read_limits(std::slice::from_mut(&mut body), None, false).expect("ordinary read");
        assert_eq!(body.source, original);
        assert!(body.read_limit.is_none());
        assert!(apply_read_limits(std::slice::from_mut(&mut body), Some(0), false).is_err());
        assert!(apply_read_limits(std::slice::from_mut(&mut body), Some(3), true).is_err());
    }

    #[test]
    fn test_filtered_to_file_matches_path_component_suffix() {
        let result = BodyResult {
            module_redirect: None,
            symbol: "f".into(),
            bodies: vec![
                body_in("crate/src/a.rs"),
                body_in("crate/src/b.rs"),
                body_in("crate/miscsrc/a.rs"),
            ],
        };
        let filtered = result.filtered_to_file(Some("src/a.rs"));
        assert_eq!(filtered.bodies.len(), 1, "suffix must respect path bounds");
        assert_eq!(filtered.bodies[0].file, "crate/src/a.rs");
    }

    #[test]
    fn test_filtered_to_file_none_keeps_all_candidates() {
        let result = BodyResult {
            module_redirect: None,
            symbol: "f".into(),
            bodies: vec![body_in("a.rs"), body_in("b.rs")],
        };
        assert_eq!(result.filtered_to_file(None).bodies.len(), 2);
    }

    #[test]
    fn test_read_source_prefers_snapshot_root_over_server_cwd_collision() {
        let tmp = tempfile::tempdir().expect("temp dir");
        std::fs::create_dir_all(tmp.path().join("src")).expect("create src");
        std::fs::write(
            tmp.path().join("src/lib.rs"),
            "pub fn from_requested_project() {}\n",
        )
        .expect("write requested project source");
        let snapshot = Snapshot::new(vec![tmp.path().to_string_lossy().to_string()]);

        let source = read_source(&snapshot, "src/lib.rs").expect("read rooted source");
        assert!(source.contains("from_requested_project"));
        assert!(
            !source.contains("pub mod auth"),
            "server cwd must not shadow the snapshot root"
        );
    }

    #[test]
    fn cached_body_relocates_definition_from_current_source() {
        for (file_name, original, edited, expected_line) in [
            (
                "lib.rs",
                "pub fn wanted() -> i32 { 42 }\n",
                "pub fn wrong() -> i32 { 99 }\n\npub fn wanted() -> i32 { 42 }\n",
                3,
            ),
            (
                "lib.py",
                "def wanted():\n    return 42\n",
                "def wrong():\n    return 99\n\ndef wanted():\n    return 42\n",
                4,
            ),
            (
                "lib.ts",
                "export function wanted() { return 42; }\n",
                "export function wrong() { return 99; }\n\nexport function wanted() { return 42; }\n",
                3,
            ),
        ] {
            let tmp = tempfile::tempdir().expect("project");
            let path = tmp.path().join(file_name);
            std::fs::write(&path, original).expect("initial source");
            let mut snapshot = Snapshot::new(vec![tmp.path().display().to_string()]);
            let mut file = crate::types::FileAnalysis::new(file_name.to_string());
            file.exports.push(crate::types::ExportSymbol::new(
                "wanted".into(),
                "function",
                "named",
                Some(1),
            ));
            snapshot.files.push(file);
            assert_eq!(query_symbol_body(&snapshot, "wanted", None).bodies.len(), 1);

            std::fs::write(&path, edited).expect("shift definition after scan");
            let result = query_symbol_body(&snapshot, "wanted", None);
            assert_eq!(result.bodies.len(), 1, "{file_name}: {result:?}");
            assert_eq!(result.bodies[0].start_line, expected_line, "{file_name}");
            assert!(result.bodies[0].source.contains("42"));
            assert!(!result.bodies[0].source.contains("99"));
        }
    }

    #[test]
    fn cached_body_does_not_relabel_removed_symbol_or_a_reference() {
        let tmp = tempfile::tempdir().expect("project");
        let path = tmp.path().join("lib.rs");
        let mut snapshot = Snapshot::new(vec![tmp.path().display().to_string()]);
        let mut file = crate::types::FileAnalysis::new("lib.rs".into());
        file.exports.push(crate::types::ExportSymbol::new(
            "wanted".into(),
            "function",
            "named",
            Some(1),
        ));
        snapshot.files.push(file);
        for replacement in [
            "pub fn wrongx() -> i32 { 42 }\n", // same-length rename
            "pub fn other() { wanted(); }\n",  // name exists only as a reference
            "// wanted\npub fn other() {}\n",  // name exists only as a comment
        ] {
            std::fs::write(&path, replacement).expect("replace source");
            assert!(
                query_symbol_body(&snapshot, "wanted", None)
                    .bodies
                    .is_empty()
            );
        }
    }

    #[test]
    fn cached_body_preserves_impl_qualification_after_line_shift() {
        let tmp = tempfile::tempdir().expect("project");
        let path = tmp.path().join("lib.rs");
        let mut snapshot = Snapshot::new(vec![tmp.path().display().to_string()]);
        let mut file = crate::types::FileAnalysis::new("lib.rs".into());
        file.impl_methods.push(crate::types::ImplMethod {
            name: "run".into(),
            qualifier: "Wanted".into(),
            line: Some(2),
            ..Default::default()
        });
        snapshot.files.push(file);
        std::fs::write(&path,
            "struct Other;\nimpl Other { fn run() { wrong(); } }\nstruct Wanted;\nimpl Wanted { fn run() { correct(); } }\n").expect("shifted impl source");
        let result = query_symbol_body(&snapshot, "Wanted::run", None);
        assert_eq!(result.bodies.len(), 1);
        assert!(result.bodies[0].source.contains("correct()"));
        assert!(!result.bodies[0].source.contains("wrong()"));
    }

    #[test]
    fn missing_authoritative_source_never_reads_server_checkout() {
        let tmp = tempfile::tempdir().expect("empty authoritative root");
        let snapshot = Snapshot::new(vec![tmp.path().display().to_string()]);
        assert!(std::path::Path::new("src/body.rs").exists());
        assert!(read_source(&snapshot, "src/body.rs").is_none());
    }

    #[test]
    fn test_query_symbol_body_resolves_python_module_const() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let source_path = tmp.path().join("markers.py");
        std::fs::write(
            &source_path,
            "FRAMEWORK_LAUNCHER_MARKERS = (\n    \"vibecrafted\",\n    \"loctree\",\n)\n",
        )
        .expect("write source");

        let mut snapshot = Snapshot::new(vec![tmp.path().to_string_lossy().to_string()]);
        let mut file = crate::types::FileAnalysis::new(source_path.to_string_lossy().to_string());
        file.local_symbols.push(crate::types::LocalSymbol {
            name: "FRAMEWORK_LAUNCHER_MARKERS".to_string(),
            kind: "const".to_string(),
            line: Some(1),
            context: "FRAMEWORK_LAUNCHER_MARKERS = (".to_string(),
            is_exported: false,
        });
        snapshot.files.push(file);

        let result = query_symbol_body(&snapshot, "FRAMEWORK_LAUNCHER_MARKERS", None);
        assert_eq!(result.bodies.len(), 1, "module const must resolve a body");
        assert!(
            result.bodies[0]
                .source
                .contains("FRAMEWORK_LAUNCHER_MARKERS")
        );
        assert!(result.bodies[0].source.contains("loctree"));
        assert_eq!(
            result.bodies[0].end_line, 4,
            "body bounded to the tuple close"
        );
        assert_eq!(result.bodies[0].extent, EXTENT_BRACKET);
        assert!(!result.bodies[0].truncated);
    }

    #[test]
    fn test_query_symbol_body_same_name_qualifiable_by_file() {
        // Audit class B: same-named functions in different files must come
        // back as distinct candidates, each selectable via file qualification.
        let tmp = tempfile::tempdir().expect("temp dir");
        let mut snapshot = Snapshot::new(vec![tmp.path().to_string_lossy().to_string()]);
        for (name, ret) in [("alpha.py", "1"), ("beta.py", "2")] {
            let source_path = tmp.path().join(name);
            std::fs::write(&source_path, format!("def build():\n    return {ret}\n"))
                .expect("write source");
            let mut file =
                crate::types::FileAnalysis::new(source_path.to_string_lossy().to_string());
            file.local_symbols.push(crate::types::LocalSymbol {
                name: "build".to_string(),
                kind: "function".to_string(),
                line: Some(1),
                context: "def build():".to_string(),
                is_exported: false,
            });
            snapshot.files.push(file);
        }

        let result = query_symbol_body(&snapshot, "build", None);
        assert_eq!(result.bodies.len(), 2, "both candidates must be returned");
        for body in &result.bodies {
            assert_eq!(body.extent, EXTENT_INDENT);
            assert!(!body.truncated);
        }

        let qualified =
            query_symbol_body(&snapshot, "build", None).filtered_to_file(Some("beta.py"));
        assert_eq!(
            qualified.bodies.len(),
            1,
            "file qualification must select one"
        );
        assert!(qualified.bodies[0].file.ends_with("beta.py"));
        assert!(qualified.bodies[0].source.contains("return 2"));
    }

    #[test]
    fn test_query_symbol_body_resolves_rust_impl_method() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let source_path = tmp.path().join("recorder.rs");
        std::fs::write(
            &source_path,
            "struct Recorder;\n\nimpl Recorder {\n    pub fn start(&self) {\n        println!(\"start\");\n    }\n}\n",
        )
        .expect("write source");

        let mut snapshot = Snapshot::new(vec![tmp.path().to_string_lossy().to_string()]);
        let mut file = crate::types::FileAnalysis::new(source_path.to_string_lossy().to_string());
        file.impl_methods.push(crate::types::ImplMethod {
            name: "start".to_string(),
            qualifier: "Recorder".to_string(),
            line: Some(4),
            visibility: crate::types::Visibility::Public,
            ..Default::default()
        });
        snapshot.files.push(file);

        let result = query_symbol_body(&snapshot, "Recorder::start", None);
        assert_eq!(result.bodies.len(), 1);
        assert!(result.bodies[0].source.contains("pub fn start(&self)"));
        assert!(result.bodies[0].source.contains("println!"));
    }

    #[test]
    fn query_symbol_body_in_resolves_against_the_explicit_root() {
        let project = tempfile::tempdir().expect("project");
        let src = project.path().join("src");
        std::fs::create_dir_all(&src).expect("src");
        std::fs::write(
            src.join("item.rs"),
            "pub fn marker_body() {\n    let value = 1;\n}\n",
        )
        .expect("write item");
        let wrong = tempfile::tempdir().expect("wrong root");
        let mut snapshot = Snapshot::new(vec![wrong.path().to_string_lossy().into_owned()]);
        let mut file = crate::types::FileAnalysis::new("src/item.rs".into());
        file.exports.push(crate::types::ExportSymbol::new(
            "marker_body".into(),
            "function",
            "named",
            Some(1),
        ));
        snapshot.files.push(file);

        let missed = query_symbol_body(&snapshot, "marker_body", None);
        assert!(
            missed.bodies.is_empty(),
            "a snapshot rooted elsewhere must not read the file: {missed:?}"
        );

        let found = query_symbol_body_in(project.path(), &snapshot, "marker_body", None);
        assert_eq!(found.bodies.len(), 1, "{found:?}");
        assert!(found.bodies[0].source.contains("let value = 1"));
        assert_eq!(found.bodies[0].start_line, 1);
    }

    #[test]
    fn w2_03_body_returns_full_extent_for_ref_slice() {
        // Multi-line ref-slice (&[...]) must not spill or fall into a truncated window
        let src = "pub const FAILURE_PHRASES: &[&str] = &[\n    \"failed\",\n    \"failure\",\n    \"timeout\",\n];\n\npub fn next_helper() -> bool {\n    true\n}";
        let lines: Vec<&str> = src.lines().collect();
        let b = extract_body(&lines, 0, 200, "rs");
        assert_eq!(b.end_line, 5, "ref slice ends on line 5 at `];`");
        assert_eq!(b.total_lines, 5);
        assert_eq!(b.extent, EXTENT_BRACKET);
        assert!(
            !b.truncated,
            "ref slice within line_cap must not be truncated"
        );
        assert!(b.source.contains("FAILURE_PHRASES"));
        assert!(b.source.contains("\"timeout\""));
        assert!(
            !b.source.contains("next_helper"),
            "must not spill into next helper"
        );

        // Also test RHS `{`
        let map_src = "pub const LOOKUP: std::collections::HashMap<&str, i32> = {\n    let mut m = std::collections::HashMap::new();\n    m.insert(\"key\", 42);\n    m\n};\n\npub fn after() {}";
        let map_lines: Vec<&str> = map_src.lines().collect();
        let mb = extract_body(&map_lines, 0, 200, "rs");
        assert_eq!(
            mb.end_line, 5,
            "block assignment ends on line 5 at closing brace"
        );
        assert_eq!(mb.total_lines, 5);
        assert_eq!(mb.extent, EXTENT_BRACE);
        assert!(!mb.truncated);
        assert!(mb.source.contains("LOOKUP"));
        assert!(mb.source.contains("insert"));
        assert!(!mb.source.contains("after"));

        // Single line ref slice
        let single = "pub const EMPTY_REF: &[&str] = &[];\npub fn following() {}";
        let single_lines: Vec<&str> = single.lines().collect();
        let sb = extract_body(&single_lines, 0, 200, "rs");
        assert_eq!(sb.end_line, 1);
        assert_eq!(sb.total_lines, 1);
        assert_eq!(sb.extent, EXTENT_BRACKET);
        assert!(!sb.truncated);
        assert!(!sb.source.contains("following"));

        // Also verify through snapshot query_symbol_body
        let tmp = tempfile::tempdir().expect("temp dir");
        let source_path = tmp.path().join("slices.rs");
        std::fs::write(
            &source_path,
            "pub const PHRASES: &[&str] = &[\n    \"alpha\",\n    \"beta\",\n];\n\npub fn helper() {}\n",
        )
        .expect("write source");

        let mut snapshot = Snapshot::new(vec![tmp.path().to_string_lossy().to_string()]);
        let mut file = crate::types::FileAnalysis::new(source_path.to_string_lossy().to_string());
        file.exports.push(crate::types::ExportSymbol {
            name: "PHRASES".to_string(),
            kind: "const".to_string(),
            line: Some(1),
            export_type: "named".to_string(),
            params: Vec::new(),
            symbol_id: Default::default(),
            access: String::new(),
        });
        snapshot.files.push(file);

        let result = query_symbol_body(&snapshot, "PHRASES", None);
        assert_eq!(result.bodies.len(), 1);
        assert_eq!(result.bodies[0].extent, EXTENT_BRACKET);
        assert!(!result.bodies[0].truncated);
        assert_eq!(result.bodies[0].end_line, 4);
        assert!(!result.bodies[0].source.contains("helper"));
    }

    #[test]
    fn test_body_file_qualification_distinguishes_twins() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let mut snapshot = Snapshot::new(vec![tmp.path().to_string_lossy().to_string()]);
        for (rel_path, ret_val) in [("src/a.rs", 10), ("src/b.rs", 20)] {
            let full_path = tmp.path().join(rel_path);
            std::fs::create_dir_all(full_path.parent().unwrap()).unwrap();
            std::fs::write(
                &full_path,
                format!("pub fn helper() -> i32 {{\n    {ret_val}\n}}\n"),
            )
            .unwrap();

            let mut file = crate::types::FileAnalysis::new(full_path.to_string_lossy().to_string());
            file.exports.push(crate::types::ExportSymbol {
                name: "helper".to_string(),
                kind: "function".to_string(),
                line: Some(1),
                export_type: "named".to_string(),
                params: Vec::new(),
                symbol_id: Default::default(),
                access: String::new(),
            });
            snapshot.files.push(file);
        }

        // Unqualified helper returns 2 twin bodies
        let unqualified = query_symbol_body(&snapshot, "helper", None);
        assert_eq!(
            unqualified.bodies.len(),
            2,
            "twins should both be found when unqualified"
        );

        // Qualified path syntax src/a.rs::helper resolves only src/a.rs
        let qual_a = query_symbol_body(&snapshot, "src/a.rs::helper", None);
        assert_eq!(
            qual_a.bodies.len(),
            1,
            "path::sym must disambiguate to src/a.rs"
        );
        assert!(qual_a.bodies[0].file.ends_with("src/a.rs"));
        assert!(qual_a.bodies[0].source.contains("10"));

        // Qualified path syntax src/b.rs::helper resolves only src/b.rs
        let qual_b = query_symbol_body(&snapshot, "src/b.rs::helper", None);
        assert_eq!(
            qual_b.bodies.len(),
            1,
            "path::sym must disambiguate to src/b.rs"
        );
        assert!(qual_b.bodies[0].file.ends_with("src/b.rs"));
        assert!(qual_b.bodies[0].source.contains("20"));

        // Suffix syntax b.rs::helper also works
        let qual_suffix = query_symbol_body(&snapshot, "b.rs::helper", None);
        assert_eq!(qual_suffix.bodies.len(), 1);
        assert!(qual_suffix.bodies[0].file.ends_with("src/b.rs"));

        // Nonexistent path returns 0 bodies
        let qual_none = query_symbol_body(&snapshot, "src/c.rs::helper", None);
        assert_eq!(qual_none.bodies.len(), 0);
    }
}
