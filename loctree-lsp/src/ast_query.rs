//! `loctree/astQuery` adapter over `loctree::ast_query`.
//!
//! Compilation, `@library/` presets, and execution live in the shared engine.
//! This module keeps the LSP wire (scope glob, paging, error kinds) and requests
//! UTF-16 columns from the engine.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use globset::{Glob, GlobSet, GlobSetBuilder};
use loctree::ast_query::{self, LiveSource};
use loctree::snapshot::Snapshot;
use serde::{Deserialize, Serialize};

use crate::live_ast::LiveAstStore;

const DEFAULT_LIMIT: usize = 100;

/// Parameters for `loctree/astQuery`.
#[derive(Debug, Deserialize)]
pub struct AstQueryParams {
    /// `auto` or a concrete language id (`javascript`, `typescript`, `tsx`).
    #[serde(default = "default_language")]
    pub language: String,
    /// Tree-sitter query text, or `@library/<name>` for a curated query.
    pub query: String,
    /// Optional file scope. Empty scope means all snapshot files.
    #[serde(default)]
    pub scope: AstQueryScope,
    /// Maximum capture entries returned. Defaults to 100.
    #[serde(default)]
    pub limit: Option<usize>,
    /// Skip this many matches before the page. The engine has no offset,
    /// so the adapter asks for `offset + limit` and drops the prefix.
    #[serde(default)]
    pub offset: Option<usize>,
    /// Workspace project root override, routed by the backend.
    #[serde(default)]
    pub project: Option<PathBuf>,
}

fn default_language() -> String {
    "auto".into()
}

/// Scope selector for `loctree/astQuery`.
#[derive(Debug, Default, Deserialize)]
pub struct AstQueryScope {
    /// Snapshot-relative or absolute file paths.
    #[serde(default)]
    pub paths: Option<Vec<PathBuf>>,
    /// Glob matched against snapshot-relative paths.
    #[serde(default)]
    pub glob: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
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

#[derive(Debug, Clone, Serialize)]
pub struct AstQueryResponse {
    pub matches: Vec<AstQueryMatch>,
    pub total: usize,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AstQueryError {
    QueryCompileError {
        line: usize,
        col: usize,
        msg: String,
    },
    LanguageUnsupported {
        language: String,
    },
    ScopeNotFound {
        reason: String,
    },
}

impl AstQueryError {
    pub fn kind(&self) -> &'static str {
        match self {
            AstQueryError::QueryCompileError { .. } => "query_compile_error",
            AstQueryError::LanguageUnsupported { .. } => "language_unsupported",
            AstQueryError::ScopeNotFound { .. } => "scope_not_found",
        }
    }
}

pub fn compute(
    snapshot: &Snapshot,
    workspace_root: &Path,
    params: &AstQueryParams,
) -> Result<AstQueryResponse, AstQueryError> {
    compute_with_live(snapshot, workspace_root, params, None)
}

/// Run the shared engine. Open buffers override disk through [`LiveSource`].
pub fn compute_with_live(
    snapshot: &Snapshot,
    workspace_root: &Path,
    params: &AstQueryParams,
    live: Option<&LiveAstStore>,
) -> Result<AstQueryResponse, AstQueryError> {
    let language = params.language.trim();
    let lang = if language.eq_ignore_ascii_case("auto") || language.is_empty() {
        None
    } else {
        Some(language)
    };
    if let Some(lang) = lang
        && ast_query::canonical_language(lang).is_none()
    {
        return Err(AstQueryError::LanguageUnsupported {
            language: lang.to_string(),
        });
    }
    let files = collect_scope(snapshot, workspace_root, &params.scope)?;
    let page = params.limit.unwrap_or(DEFAULT_LIMIT);
    let offset = params.offset.unwrap_or(0);
    let buffers = live.map(|store| OpenBuffers {
        store,
        root: workspace_root,
    });
    let request = ast_query::AstQueryRequest {
        root: workspace_root,
        query: &params.query,
        lang,
        files: &files,
        limit: Some(offset.saturating_add(page)),
        live: buffers.as_ref().map(|item| item as &dyn LiveSource),
    };
    let report =
        ast_query::execute_ast_query_utf16(snapshot, &request).map_err(map_engine_error)?;
    let mut matches = report.matches;
    if offset < matches.len() {
        matches = matches.split_off(offset);
    } else {
        matches.clear();
    }
    let matches = matches.into_iter().map(to_lsp_match).collect::<Vec<_>>();
    let truncated = offset + matches.len() < report.total;
    Ok(AstQueryResponse {
        total: report.total,
        truncated,
        matches,
    })
}

struct OpenBuffers<'a> {
    store: &'a LiveAstStore,
    root: &'a Path,
}

impl LiveSource for OpenBuffers<'_> {
    fn text(&self, rel: &str) -> Option<String> {
        let doc = self.store.get_for_path(self.root, rel)?;
        Some(String::from_utf8_lossy(&doc.tree.source).into_owned())
    }
}

fn to_lsp_match(item: ast_query::AstQueryMatch) -> AstQueryMatch {
    AstQueryMatch {
        file: item.file,
        line: item.line,
        column: item.column,
        byte_start: item.byte_start,
        byte_end: item.byte_end,
        capture_name: item.capture_name,
        snippet: item.snippet,
        pattern_index: item.pattern_index,
        language: item.language,
        enclosing_symbol: item.enclosing_symbol,
    }
}

fn map_engine_error(err: ast_query::AstQueryError) -> AstQueryError {
    match err {
        ast_query::AstQueryError::QueryCompile {
            line, col, message, ..
        } => AstQueryError::QueryCompileError {
            line,
            col,
            msg: message,
        },
        ast_query::AstQueryError::LanguageUnsupported { language, .. } => {
            AstQueryError::LanguageUnsupported { language }
        }
        ast_query::AstQueryError::ScopeNotFound { path } => AstQueryError::ScopeNotFound {
            reason: format!("no snapshot file matches '{path}'"),
        },
    }
}

pub fn to_lsp_error(err: AstQueryError) -> tower_lsp::jsonrpc::Error {
    use tower_lsp::jsonrpc::{Error, ErrorCode};

    let data = match &err {
        AstQueryError::QueryCompileError { line, col, msg } => serde_json::json!({
            "kind": err.kind(),
            "line": line,
            "col": col,
            "message": msg,
        }),
        AstQueryError::LanguageUnsupported { language } => serde_json::json!({
            "kind": err.kind(),
            "language": language,
        }),
        AstQueryError::ScopeNotFound { reason } => serde_json::json!({
            "kind": err.kind(),
            "reason": reason,
        }),
    };

    Error {
        code: ErrorCode::InvalidParams,
        message: err.kind().into(),
        data: Some(data),
    }
}

pub fn capability_json() -> serde_json::Value {
    serde_json::json!({
        "available": true,
        "languages": ast_query::SUPPORTED_LANGUAGES,
        "scope": "snapshot_files",
        "liveDocumentCache": true,
        "liveDocumentCacheNote": "open documents override disk through LiveSource on \
                                  loctree::ast_query; the cache is crate::live_ast. \
                                  Closed files are read by the shared engine.",
        "paging": ["limit", "offset", "total", "truncated"],
    })
}

fn collect_scope(
    snapshot: &Snapshot,
    workspace_root: &Path,
    scope: &AstQueryScope,
) -> Result<Vec<String>, AstQueryError> {
    let path_filter = scope.paths.as_ref().map(|paths| {
        paths
            .iter()
            .map(|path| normalize_scope_path(workspace_root, path))
            .collect::<HashSet<_>>()
    });
    let glob_filter = compile_glob(scope.glob.as_deref())?;

    let mut files = Vec::new();
    for file in &snapshot.files {
        let rel = file.path.trim_start_matches("./").to_string();
        if let Some(paths) = &path_filter {
            let abs = workspace_root.join(&rel).to_string_lossy().into_owned();
            if !paths.contains(&rel) && !paths.contains(&abs) {
                continue;
            }
        }
        if let Some(glob) = &glob_filter
            && !glob.is_match(&rel)
        {
            continue;
        }
        files.push(rel);
    }

    if files.is_empty() {
        return Err(AstQueryError::ScopeNotFound {
            reason: "no snapshot files matched the requested astQuery scope".into(),
        });
    }
    Ok(files)
}

fn compile_glob(pattern: Option<&str>) -> Result<Option<GlobSet>, AstQueryError> {
    let Some(pattern) = pattern else {
        return Ok(None);
    };
    let glob = Glob::new(pattern).map_err(|err| AstQueryError::ScopeNotFound {
        reason: format!("invalid glob `{pattern}`: {err}"),
    })?;
    let mut builder = GlobSetBuilder::new();
    builder.add(glob);
    builder
        .build()
        .map(Some)
        .map_err(|err| AstQueryError::ScopeNotFound {
            reason: format!("invalid glob `{pattern}`: {err}"),
        })
}

fn normalize_scope_path(workspace_root: &Path, path: &Path) -> String {
    if path.is_absolute() {
        path.to_string_lossy().into_owned()
    } else {
        let rel = path.to_string_lossy().trim_start_matches("./").to_string();
        workspace_root.join(&rel).to_string_lossy().into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loctree::snapshot::Snapshot;
    use loctree::types::FileAnalysis;

    fn file(path: &str, language: &str) -> FileAnalysis {
        serde_json::from_value(serde_json::json!({
            "path": path,
            "language": language
        }))
        .expect("file analysis")
    }

    fn params(language: &str, query: &str) -> AstQueryParams {
        AstQueryParams {
            language: language.into(),
            query: query.into(),
            scope: AstQueryScope::default(),
            limit: None,
            offset: None,
            project: None,
        }
    }

    #[test]
    fn params_deserialize_minimal() {
        let json = serde_json::json!({
            "language": "typescript",
            "query": "(lexical_declaration) @decl"
        });
        let parsed: AstQueryParams = serde_json::from_value(json).expect("params parse");
        assert_eq!(parsed.language, "typescript");
        assert_eq!(parsed.query, "(lexical_declaration) @decl");
        assert!(parsed.scope.paths.is_none());
        assert!(parsed.scope.glob.is_none());
        assert!(parsed.limit.is_none());
        assert!(parsed.offset.is_none());
    }

    #[test]
    fn capture_column_survives_source_replacement() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let path = root.join("demo.ts");
        let prefix = "// line one\n/*😀é*/ ";
        std::fs::write(&path, format!("{prefix}const x = 1;")).unwrap();
        let mut snapshot = Snapshot::new(vec![root.display().to_string()]);
        snapshot.files.push(file("demo.ts", "typescript"));
        let request = ast_query::AstQueryRequest {
            root,
            query: "(lexical_declaration) @decl",
            lang: Some("typescript"),
            files: &[],
            limit: None,
            live: None,
        };
        let bytes = ast_query::execute_ast_query(&snapshot, &request).unwrap();
        assert_eq!(bytes.matches[0].column, "/*😀é*/ ".len() + 1);
        let mut report = ast_query::execute_ast_query_utf16(&snapshot, &request).unwrap();
        let capture = report.matches.pop().unwrap();
        assert_eq!(capture.byte_start, prefix.len());
        // The original offset now falls inside a multi-byte character.
        std::fs::write(&path, format!("{}😀", " ".repeat(prefix.len() - 1))).unwrap();
        let projected = to_lsp_match(capture);
        assert_eq!((projected.line, projected.column), (2, 9));
        assert_eq!(projected.byte_start, prefix.len());
    }

    #[test]
    fn query_matches_typescript_fixture() {
        let temp = tempfile::tempdir().expect("tempdir");
        let src = temp.path().join("src");
        std::fs::create_dir_all(&src).expect("mkdir");
        std::fs::write(src.join("demo.ts"), "export const answer: number = 42;\n").expect("write");

        let mut snapshot = Snapshot::new(vec![temp.path().display().to_string()]);
        snapshot.files.push(file("src/demo.ts", "typescript"));

        let response = compute(
            &snapshot,
            temp.path(),
            &params("typescript", "(lexical_declaration) @decl"),
        )
        .expect("ast query");

        assert_eq!(response.total, 1);
        assert_eq!(response.matches[0].file, "src/demo.ts");
        assert_eq!(response.matches[0].capture_name, "decl");
        assert!(response.matches[0].snippet.contains("answer"));
    }

    #[test]
    fn unsupported_language_is_typed_error() {
        let snapshot = Snapshot::new(vec!["src".into()]);
        let err = compute(&snapshot, Path::new("."), &params("ruby", "(program) @m"))
            .expect_err("typed error");
        assert_eq!(err.kind(), "language_unsupported");
    }

    #[test]
    fn scope_glob_filters_snapshot_files() {
        let temp = tempfile::tempdir().expect("tempdir");
        let src = temp.path().join("src");
        std::fs::create_dir_all(&src).expect("mkdir");
        std::fs::write(src.join("a.ts"), "const a = 1;\n").expect("write a");
        std::fs::write(src.join("b.js"), "const b = 2;\n").expect("write b");

        let mut snapshot = Snapshot::new(vec![temp.path().display().to_string()]);
        snapshot.files.push(file("src/a.ts", "typescript"));
        snapshot.files.push(file("src/b.js", "javascript"));

        let query = AstQueryParams {
            language: "auto".into(),
            query: "(lexical_declaration) @decl".into(),
            scope: AstQueryScope {
                paths: None,
                glob: Some("**/*.ts".into()),
            },
            limit: None,
            offset: None,
            project: None,
        };
        let response = compute(&snapshot, temp.path(), &query).expect("ast query");

        assert_eq!(response.total, 1);
        assert_eq!(response.matches[0].file, "src/a.ts");
    }

    #[test]
    fn curated_library_query_is_available_for_typescript() {
        let temp = tempfile::tempdir().expect("tempdir");
        let src = temp.path().join("src");
        std::fs::create_dir_all(&src).expect("mkdir");
        std::fs::write(src.join("demo.ts"), "const answer = 42;\n").expect("write");

        let mut snapshot = Snapshot::new(vec![temp.path().display().to_string()]);
        snapshot.files.push(file("src/demo.ts", "typescript"));

        let response = compute(
            &snapshot,
            temp.path(),
            &params("typescript", "@library/lexical_declarations"),
        )
        .expect("library query");

        assert_eq!(response.total, 1);
        assert_eq!(response.matches[0].capture_name, "declaration");
    }

    #[test]
    fn capability_reports_available_languages_and_live_cache() {
        let cap = capability_json();
        assert_eq!(cap["available"], true);
        assert_eq!(cap["liveDocumentCache"], true);
        assert!(
            cap["liveDocumentCacheNote"]
                .as_str()
                .expect("note string")
                .contains("live_ast")
        );
        assert!(
            cap["languages"]
                .as_array()
                .expect("languages array")
                .iter()
                .any(|lang| lang == "typescript")
        );
    }

    #[test]
    fn live_document_overrides_disk_source() {
        let temp = tempfile::tempdir().expect("tempdir");
        let src = temp.path().join("src");
        std::fs::create_dir_all(&src).expect("mkdir");
        std::fs::write(src.join("demo.ts"), "// nothing here\n").expect("write disk");

        let mut snapshot = Snapshot::new(vec![temp.path().display().to_string()]);
        snapshot.files.push(file("src/demo.ts", "typescript"));

        let store = LiveAstStore::new();
        let abs = src.join("demo.ts");
        let uri = tower_lsp::lsp_types::Url::from_file_path(&abs).expect("uri");
        store
            .update(&uri, 1, "export const answer: number = 42;\n")
            .expect("live parse");

        let query = params("typescript", "(lexical_declaration) @decl");
        let with_live = compute_with_live(&snapshot, temp.path(), &query, Some(&store))
            .expect("ast query with live");
        assert_eq!(with_live.total, 1, "live tree carries the declaration");
        assert!(with_live.matches[0].snippet.contains("answer"));

        let from_disk =
            compute_with_live(&snapshot, temp.path(), &query, None).expect("ast query disk");
        assert_eq!(from_disk.total, 0);
    }

    #[test]
    fn live_store_without_open_uri_falls_back_to_disk() {
        let temp = tempfile::tempdir().expect("tempdir");
        let src = temp.path().join("src");
        std::fs::create_dir_all(&src).expect("mkdir");
        std::fs::write(src.join("disk_only.ts"), "export const a = 1;\n").expect("write disk");

        let mut snapshot = Snapshot::new(vec![temp.path().display().to_string()]);
        snapshot.files.push(file("src/disk_only.ts", "typescript"));

        let store = LiveAstStore::new();
        let response = compute_with_live(
            &snapshot,
            temp.path(),
            &params("typescript", "(lexical_declaration) @decl"),
            Some(&store),
        )
        .expect("ast query falls back");
        assert_eq!(response.total, 1);
    }
}
