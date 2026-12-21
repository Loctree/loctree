//! Shared Tree-sitter S-expression query executor.
//!
//! MCP uses byte columns and LSP uses [`execute_ast_query_utf16`]. Both share
//! compilation, `@library/` presets, predicate evaluation, and match metadata.
//! The LSP file `loctree-lsp/src/ast_query.rs` stays an adapter over this surface.

mod engine;
mod languages;
mod library;

pub use engine::{
    AstQueryError, AstQueryMatch, AstQueryReport, AstQueryRequest, LiveSource, execute_ast_query,
    execute_ast_query_utf16,
};
pub use languages::{
    SUPPORTED_LANGUAGES, canonical_language, is_zig_language_alias, is_zig_path, language_for_id,
    language_for_path,
};
pub use library::{library_query, member_patterns};
