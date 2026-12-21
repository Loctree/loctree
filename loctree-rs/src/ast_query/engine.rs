//! Execute one S-expression against snapshot files.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use loctree_ast::{Parser, Query, QueryCursor, StreamingIterator};
use serde::{Deserialize, Serialize};
use tree_sitter::{QueryError, QueryErrorKind};

use crate::snapshot::Snapshot;
use crate::types::FileAnalysis;

use super::languages::{
    SUPPORTED_LANGUAGES, canonical_language, language_for_id, language_for_path,
};
use super::library::{LibrarySource, library_query};

const SNIPPET_CHARS: usize = 200;

/// Open-buffer override. `text` returns the unsaved buffer for a
/// snapshot-relative path, or `None` when the file is not open.
pub trait LiveSource {
    fn text(&self, rel: &str) -> Option<String>;
}

/// One query execution.
pub struct AstQueryRequest<'a> {
    pub root: &'a Path,
    pub query: &'a str,
    pub lang: Option<&'a str>,
    pub files: &'a [String],
    pub limit: Option<usize>,
    pub live: Option<&'a dyn LiveSource>,
}

/// One capture inside a query match.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AstQueryMatch {
    pub file: String,
    pub line: usize,
    pub column: usize,
    pub byte_start: usize,
    pub byte_end: usize,
    pub capture_name: String,
    pub snippet: String,
    pub pattern_index: usize,
    pub language: String,
    pub enclosing_symbol: Option<String>,
}

/// Matches plus the accounting a caller needs to trust a partial answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AstQueryReport {
    pub matches: Vec<AstQueryMatch>,
    pub total: usize,
    pub truncated: bool,
    pub languages_scanned: Vec<String>,
    pub files_scanned: usize,
    pub files_skipped: usize,
}

/// Query failures that are the caller's input, not an internal panic.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
// `kind` is already the compile-diagnostic field. The variant tag uses
// `error` so serde's internally tagged representation can carry both.
#[serde(tag = "error", rename_all = "snake_case")]
pub enum AstQueryError {
    QueryCompile {
        byte_offset: usize,
        line: usize,
        col: usize,
        kind: String,
        message: String,
    },
    LanguageUnsupported {
        language: String,
        supported: Vec<String>,
    },
    ScopeNotFound {
        path: String,
    },
}

impl std::fmt::Display for AstQueryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AstQueryError::QueryCompile {
                line,
                col,
                kind,
                message,
                ..
            } => write!(f, "query compile error ({kind}) at {line}:{col}: {message}"),
            AstQueryError::LanguageUnsupported {
                language,
                supported,
            } => write!(
                f,
                "unsupported language '{language}' (supported: {})",
                supported.join(", ")
            ),
            AstQueryError::ScopeNotFound { path } => {
                write!(f, "no snapshot file matches '{path}'")
            }
        }
    }
}

impl std::error::Error for AstQueryError {}

/// Run `req.query` over the snapshot.
///
/// `lang: None` compiles the query once per language present in the scope.
/// A language whose node types do not appear in the query is skipped. When
/// every candidate language fails to compile, the error is the one from the
/// language that owns the most files in scope.
pub fn execute_ast_query(
    snapshot: &Snapshot,
    req: &AstQueryRequest<'_>,
) -> Result<AstQueryReport, AstQueryError> {
    execute_with_column_width(snapshot, req, <[u8]>::len)
}

/// Like [`execute_ast_query`], with one-based UTF-16 columns for LSP.
/// Byte ranges still refer to the exact buffer parsed by Tree-sitter.
pub fn execute_ast_query_utf16(
    snapshot: &Snapshot,
    req: &AstQueryRequest<'_>,
) -> Result<AstQueryReport, AstQueryError> {
    execute_with_column_width(snapshot, req, |prefix| {
        String::from_utf8_lossy(prefix).encode_utf16().count()
    })
}

fn execute_with_column_width(
    snapshot: &Snapshot,
    req: &AstQueryRequest<'_>,
    width: fn(&[u8]) -> usize,
) -> Result<AstQueryReport, AstQueryError> {
    let selected = select_files(snapshot, req.root, req.files)?;
    let forced = match req.lang {
        Some(lang) => Some(require_language(lang)?),
        None => None,
    };

    let mut counts: HashMap<&'static str, usize> = HashMap::new();
    for file in &selected {
        if let Some(lang) = file_language(file, forced) {
            *counts.entry(lang).or_default() += 1;
        }
    }
    let mut candidates: Vec<&'static str> = counts.keys().copied().collect();
    if let Some(forced) = forced
        && !candidates.contains(&forced)
    {
        candidates.push(forced);
    }
    candidates.sort_by(|left, right| {
        counts
            .get(right)
            .copied()
            .unwrap_or(0)
            .cmp(&counts.get(left).copied().unwrap_or(0))
            .then_with(|| left.cmp(right))
    });

    let mut compiled: Vec<Compiled> = Vec::new();
    let mut failures: Vec<(&'static str, QueryError)> = Vec::new();
    let mut missing_library: Option<String> = None;
    for lang in &candidates {
        let Some(grammar) = language_for_id(lang) else {
            continue;
        };
        let source = match library_query(lang, req.query) {
            LibrarySource::Raw(text) | LibrarySource::Preset(text) => text,
            LibrarySource::Missing { name } => {
                missing_library = Some(name);
                continue;
            }
            LibrarySource::Invalid { name } => {
                return Err(AstQueryError::QueryCompile {
                    byte_offset: 0,
                    line: 1,
                    col: 1,
                    kind: "library".to_string(),
                    message: format!("invalid query library name `{name}`"),
                });
            }
        };
        match Query::new(&grammar, &source) {
            Ok(query) => compiled.push(Compiled {
                language: (*lang).to_string(),
                grammar,
                query,
            }),
            Err(error) => failures.push((lang, error)),
        }
    }

    if compiled.is_empty() && !failures.is_empty() {
        let (lang, error) = dominant_failure(&failures, &counts);
        return Err(compile_error(lang, error));
    }
    if compiled.is_empty()
        && let Some(name) = missing_library
    {
        return Err(AstQueryError::QueryCompile {
            byte_offset: 0,
            line: 1,
            col: 1,
            kind: "library".to_string(),
            message: format!("query library `{name}` is not available for the files in scope"),
        });
    }

    let limit = req.limit.unwrap_or(usize::MAX);
    let mut matches = Vec::new();
    let mut total = 0usize;
    let mut files_scanned = 0usize;
    let mut files_skipped = 0usize;
    let mut languages_scanned: Vec<String> = Vec::new();

    for file in &selected {
        let Some(lang) = file_language(file, forced) else {
            files_skipped += 1;
            continue;
        };
        let Some(compiled_lang) = compiled.iter().find(|item| item.language == lang) else {
            files_skipped += 1;
            continue;
        };
        let Some(bytes) = load_bytes(req, &file.path) else {
            files_skipped += 1;
            continue;
        };
        let mut parser = Parser::new();
        if parser.set_language(&compiled_lang.grammar).is_err() {
            files_skipped += 1;
            continue;
        }
        let Some(tree) = parser.parse(&bytes, None) else {
            files_skipped += 1;
            continue;
        };
        files_scanned += 1;
        if !languages_scanned.iter().any(|seen| seen == lang) {
            languages_scanned.push(lang.to_string());
        }

        let capture_names = compiled_lang.query.capture_names();
        let mut cursor = QueryCursor::new();
        let mut query_matches =
            cursor.matches(&compiled_lang.query, tree.root_node(), bytes.as_slice());
        while let Some(query_match) = query_matches.next() {
            let pattern_index = query_match.pattern_index;
            for capture in query_match.captures {
                total += 1;
                if matches.len() >= limit {
                    continue;
                }
                let node = capture.node;
                let start = node.start_position();
                let range = node.byte_range();
                let capture_name = capture_names
                    .get(capture.index as usize)
                    .copied()
                    .unwrap_or("capture")
                    .to_string();
                matches.push(AstQueryMatch {
                    file: file.path.clone(),
                    line: start.row + 1,
                    column: width(&bytes[range.start - start.column..range.start]) + 1,
                    byte_start: range.start,
                    byte_end: range.end,
                    capture_name,
                    snippet: snippet(&bytes, range.start, range.end),
                    pattern_index,
                    language: lang.to_string(),
                    enclosing_symbol: enclosing_symbol(file, start.row + 1),
                });
            }
        }
    }

    languages_scanned.sort();
    Ok(AstQueryReport {
        truncated: total > matches.len(),
        total,
        matches,
        languages_scanned,
        files_scanned,
        files_skipped,
    })
}

struct Compiled {
    language: String,
    grammar: loctree_ast::Language,
    query: Query,
}

fn require_language(lang: &str) -> Result<&'static str, AstQueryError> {
    canonical_language(lang).ok_or_else(|| AstQueryError::LanguageUnsupported {
        language: lang.to_string(),
        supported: SUPPORTED_LANGUAGES
            .iter()
            .map(|id| (*id).to_string())
            .collect(),
    })
}

fn file_language(file: &FileAnalysis, forced: Option<&'static str>) -> Option<&'static str> {
    let detected = language_for_path(&file.path, &file.language)?;
    match forced {
        Some(forced) if forced == detected => Some(detected),
        Some(_) => None,
        None => Some(detected),
    }
}

fn select_files<'a>(
    snapshot: &'a Snapshot,
    root: &Path,
    requested: &[String],
) -> Result<Vec<&'a FileAnalysis>, AstQueryError> {
    if requested.is_empty() {
        return Ok(snapshot.files.iter().collect());
    }
    // LSP supplies every path for a whole-workspace request. Only partial
    // names need a suffix search, and an exact hit must not widen the scope.
    let key = |path: &str| {
        let path = normalize_rel(path);
        if !Path::new(&path).has_root() {
            return path;
        }
        Path::new(&path)
            .strip_prefix(root)
            .map(|rel| rel.to_string_lossy().replace('\\', "/"))
            .unwrap_or(path)
    };
    let mut exact = HashMap::with_capacity(snapshot.files.len());
    for file in &snapshot.files {
        exact.entry(key(&file.path)).or_insert(file);
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for path in requested {
        let want = key(path);
        if let Some(&file) = exact.get(&want) {
            if seen.insert(&file.path) {
                out.push(file);
            }
            continue;
        }
        if Path::new(path).has_root() {
            return Err(AstQueryError::ScopeNotFound { path: path.clone() });
        }
        let suffix = format!("/{want}");
        let mut matched = false;
        for file in &snapshot.files {
            if normalize_rel(&file.path).ends_with(&suffix) {
                matched = true;
                if seen.insert(&file.path) {
                    out.push(file);
                }
            }
        }
        if !matched {
            return Err(AstQueryError::ScopeNotFound { path: path.clone() });
        }
    }
    Ok(out)
}

fn normalize_rel(path: &str) -> String {
    path.trim().trim_start_matches("./").replace('\\', "/")
}

fn load_bytes(req: &AstQueryRequest<'_>, rel: &str) -> Option<Vec<u8>> {
    if let Some(live) = req.live
        && let Some(text) = live.text(rel)
    {
        return Some(text.into_bytes());
    }
    crate::fs_utils::read_within(req.root, &req.root.join(rel)).ok()
}

fn enclosing_symbol(file: &FileAnalysis, line: usize) -> Option<String> {
    let mut best: Option<(usize, String)> = None;
    let consider = |best: &mut Option<(usize, String)>, start: Option<usize>, name: &str| {
        let Some(start) = start else {
            return;
        };
        if start == 0 || start > line || name.is_empty() {
            return;
        }
        let replace = best.as_ref().is_none_or(|(at, _)| start >= *at);
        if replace {
            *best = Some((start, name.to_string()));
        }
    };
    for export in &file.exports {
        consider(&mut best, export.line, &export.name);
    }
    for local in &file.local_symbols {
        consider(&mut best, local.line, &local.name);
    }
    for method in &file.impl_methods {
        consider(&mut best, method.line, &method.name);
    }
    best.map(|(_, name)| name)
}

fn snippet(source: &[u8], start: usize, end: usize) -> String {
    let start = start.min(source.len());
    let end = end.min(source.len()).max(start);
    let mut out = String::from_utf8_lossy(&source[start..end]).into_owned();
    if out.chars().count() > SNIPPET_CHARS {
        out = out.chars().take(SNIPPET_CHARS).collect();
    }
    out
}

fn node_types_do_not_apply(error: &QueryError) -> bool {
    matches!(error.kind, QueryErrorKind::NodeType | QueryErrorKind::Field)
}

fn dominant_failure<'a>(
    failures: &'a [(&'static str, QueryError)],
    counts: &HashMap<&'static str, usize>,
) -> (&'a str, &'a QueryError) {
    // Prefer a real syntax/predicate error over "this language has no such
    // node", and among those the language with the most files in scope.
    let mut best = &failures[0];
    for failure in failures.iter().skip(1) {
        let best_hard = !node_types_do_not_apply(&best.1);
        let this_hard = !node_types_do_not_apply(&failure.1);
        let best_count = counts.get(best.0).copied().unwrap_or(0);
        let this_count = counts.get(failure.0).copied().unwrap_or(0);
        let take = match (this_hard, best_hard) {
            (true, false) => true,
            (false, true) => false,
            _ => this_count > best_count,
        };
        if take {
            best = failure;
        }
    }
    (best.0, &best.1)
}

fn compile_error(language: &str, error: &QueryError) -> AstQueryError {
    AstQueryError::QueryCompile {
        byte_offset: error.offset,
        line: error.row + 1,
        col: error.column + 1,
        kind: query_error_kind(&error.kind).to_string(),
        message: format!("{language}: {}", error.message),
    }
}

fn query_error_kind(kind: &QueryErrorKind) -> &'static str {
    match kind {
        QueryErrorKind::Syntax => "syntax",
        QueryErrorKind::NodeType => "node_type",
        QueryErrorKind::Field => "field",
        QueryErrorKind::Capture => "capture",
        QueryErrorKind::Predicate => "predicate",
        QueryErrorKind::Structure => "structure",
        QueryErrorKind::Language => "language",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{ExportSymbol, FileAnalysis};
    use std::collections::HashMap;

    struct MapLive(HashMap<String, String>);

    impl LiveSource for MapLive {
        fn text(&self, rel: &str) -> Option<String> {
            self.0.get(rel).cloned()
        }
    }

    fn export(name: &str, line: usize) -> ExportSymbol {
        ExportSymbol {
            name: name.to_string(),
            kind: "function".to_string(),
            export_type: "named".to_string(),
            line: Some(line),
            params: Vec::new(),
            symbol_id: Default::default(),
            access: String::new(),
        }
    }

    fn write_fixture(dir: &Path, rel: &str, source: &str, language: &str) -> Snapshot {
        let path = dir.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("mkdir");
        }
        std::fs::write(&path, source).expect("write");
        let mut file = FileAnalysis::new(rel.to_string());
        file.language = language.to_string();
        file.exports.push(export("keep", 1));
        let mut snapshot = Snapshot::new(vec![dir.display().to_string()]);
        snapshot.files.push(file);
        snapshot
    }

    #[cfg(unix)]
    #[test]
    fn disk_query_skips_indexed_file_replaced_by_external_symlink() {
        let root = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let snapshot = write_fixture(root.path(), "x.ts", "const before = 1;", "typescript");
        let path = root.path().join("x.ts");
        let outside = other.path().join("external.ts");
        std::fs::write(&outside, "const outside = 2;").unwrap();
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(outside, path).unwrap();
        let report = execute_ast_query(
            &snapshot,
            &AstQueryRequest {
                root: root.path(),
                query: "(identifier) @id",
                lang: Some("ts"),
                files: &[],
                limit: None,
                live: None,
            },
        )
        .unwrap();
        assert!(report.matches.is_empty());
        assert_eq!(report.files_skipped, 1);
    }

    #[test]
    fn exact_scope_wins_over_suffix_and_preserves_request_order() {
        let root = Path::new("/workspace");
        let mut snapshot = Snapshot::new(vec![]);
        for path in ["nested/src/a.ts", "src/a.ts", "src/b.ts", "nested/b.ts"] {
            snapshot.files.push(FileAnalysis::new(path.into()));
        }
        let paths = ["./src/a.ts", "/workspace/src/b.ts", "src\\a.ts", "b.ts"].map(String::from);
        let hits = select_files(&snapshot, root, &paths).unwrap();
        assert_eq!(
            hits.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(),
            ["src/a.ts", "src/b.ts", "nested/b.ts"]
        );
        assert!(matches!(
            select_files(&snapshot, root, &["/workspace/b.ts".into()]),
            Err(AstQueryError::ScopeNotFound { .. })
        ));
    }

    #[test]
    fn predicate_keeps_only_the_equal_capture() {
        let dir = tempfile::tempdir().expect("temp");
        let source = "const keep = 1;\nconst drop = 2;\n";
        let snapshot = write_fixture(dir.path(), "src/ids.ts", source, "typescript");
        let query = "(lexical_declaration (variable_declarator name: (identifier) @name) (#eq? @name \"keep\"))";
        let report = execute_ast_query(
            &snapshot,
            &AstQueryRequest {
                root: dir.path(),
                query,
                lang: Some("ts"),
                files: &[],
                limit: None,
                live: None,
            },
        )
        .expect("query");
        assert_eq!(report.matches.len(), 1);
        assert_eq!(report.matches[0].snippet, "keep");
        assert_eq!(report.matches[0].language, "typescript");
        assert_eq!(report.matches[0].pattern_index, 0);
        assert_eq!(report.matches[0].enclosing_symbol.as_deref(), Some("keep"));
        assert_eq!(report.languages_scanned, vec!["typescript".to_string()]);
        assert_eq!(report.files_scanned, 1);
    }

    #[test]
    fn auto_language_skips_grammars_whose_node_types_do_not_apply() {
        let dir = tempfile::tempdir().expect("temp");
        let snapshot = write_fixture(
            dir.path(),
            "src/lib.rs",
            "fn keep() {}\nfn other() {}\n",
            "rust",
        );
        let report = execute_ast_query(
            &snapshot,
            &AstQueryRequest {
                root: dir.path(),
                query: "(function_item name: (identifier) @name (#eq? @name \"keep\"))",
                lang: None,
                files: &[],
                limit: Some(10),
                live: None,
            },
        )
        .expect("rust node types do not have to compile for every grammar");
        assert_eq!(report.matches.len(), 1);
        assert_eq!(report.matches[0].language, "rust");
        assert_eq!(report.matches[0].snippet, "keep");
    }

    #[test]
    fn syntax_error_reports_byte_line_and_column() {
        let dir = tempfile::tempdir().expect("temp");
        let snapshot = write_fixture(dir.path(), "src/lib.rs", "fn keep() {}\n", "rust");
        let error = execute_ast_query(
            &snapshot,
            &AstQueryRequest {
                root: dir.path(),
                query: "(identifier",
                lang: Some("rust"),
                files: &[],
                limit: None,
                live: None,
            },
        )
        .expect_err("unclosed pattern");
        match error {
            AstQueryError::QueryCompile {
                byte_offset,
                line,
                col,
                kind,
                ..
            } => {
                assert_eq!(kind, "syntax");
                assert!(line >= 1, "line is 1-based, got {line}");
                assert!(col >= 1, "col is 1-based, got {col}");
                assert!(byte_offset > 0 || line == 1);
            }
            other => panic!("expected QueryCompile, got {other:?}"),
        }
    }

    #[test]
    fn unsupported_language_lists_the_eight_grammars() {
        let snapshot = Snapshot::new(vec![".".into()]);
        let error = execute_ast_query(
            &snapshot,
            &AstQueryRequest {
                root: Path::new("."),
                query: "(identifier) @id",
                lang: Some("cobol"),
                files: &[],
                limit: None,
                live: None,
            },
        )
        .expect_err("cobol");
        match error {
            AstQueryError::LanguageUnsupported {
                language,
                supported,
            } => {
                assert_eq!(language, "cobol");
                assert!(supported.contains(&"rust".to_string()));
                assert!(supported.contains(&"cpp".to_string()));
                assert!(supported.contains(&"objc".to_string()));
                assert_eq!(supported.len(), SUPPORTED_LANGUAGES.len());
            }
            other => panic!("expected LanguageUnsupported, got {other:?}"),
        }
    }

    #[test]
    fn missing_scope_names_the_path() {
        let dir = tempfile::tempdir().expect("temp");
        let snapshot = write_fixture(dir.path(), "src/lib.rs", "fn keep() {}\n", "rust");
        let error = execute_ast_query(
            &snapshot,
            &AstQueryRequest {
                root: dir.path(),
                query: "(identifier) @id",
                lang: Some("rust"),
                files: &["src/missing.rs".to_string()],
                limit: None,
                live: None,
            },
        )
        .expect_err("scope");
        assert_eq!(
            error,
            AstQueryError::ScopeNotFound {
                path: "src/missing.rs".to_string()
            }
        );
    }

    #[test]
    fn live_source_overrides_disk() {
        let dir = tempfile::tempdir().expect("temp");
        let snapshot = write_fixture(dir.path(), "src/ids.ts", "const keep = 1;\n", "typescript");
        let live = MapLive(HashMap::from([(
            "src/ids.ts".to_string(),
            "const keep = 99;\n".to_string(),
        )]));
        let report = execute_ast_query(
            &snapshot,
            &AstQueryRequest {
                root: dir.path(),
                query: "(lexical_declaration (variable_declarator name: (identifier) @name))",
                lang: Some("typescript"),
                files: &["src/ids.ts".to_string()],
                limit: None,
                live: Some(&live),
            },
        )
        .expect("live");
        assert!(
            report
                .matches
                .iter()
                .any(|hit| hit.snippet == "keep" && hit.line == 1),
            "live buffer still exposes the capture: {report:?}"
        );
        let decl = execute_ast_query(
            &snapshot,
            &AstQueryRequest {
                root: dir.path(),
                query: "@library/lexical_declarations",
                lang: None,
                files: &["src/ids.ts".to_string()],
                limit: None,
                live: Some(&live),
            },
        )
        .expect("library");
        assert_eq!(decl.matches.len(), 1);
        assert!(decl.matches[0].snippet.contains("keep"));
        assert!(decl.matches[0].snippet.contains("99"));
    }
}
