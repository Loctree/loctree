//! Curated `@library/<name>` presets.
//!
//! Presets live in this module so the executor does not read `loctree-lsp/queries`
//! at runtime. A name that a language does not define is a skip, not a crash:
//! the caller compiles once per language and keeps the languages that apply.

/// Resolve `@library/<name>` for one canonical language.
///
/// Returns `None` when `query` is not a library reference (the caller should
/// use the raw S-expression) or when this language has no preset under `name`.
pub fn library_query(language: &str, query: &str) -> LibrarySource {
    let Some(name) = query.trim().strip_prefix("@library/") else {
        return LibrarySource::Raw(query.to_string());
    };
    let name = name.trim();
    if name.is_empty()
        || !name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
    {
        return LibrarySource::Invalid {
            name: name.to_string(),
        };
    }
    match (language, name) {
        ("javascript" | "typescript" | "tsx", "lexical_declarations") => {
            LibrarySource::Preset("(lexical_declaration) @declaration".to_string())
        }
        _ => LibrarySource::Missing {
            name: name.to_string(),
        },
    }
}

/// How a query string resolves for one language.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LibrarySource {
    /// Not an `@library/` reference.
    Raw(String),
    /// Preset text for this language.
    Preset(String),
    /// The name is well-formed but this language has no preset.
    Missing { name: String },
    /// The name contains characters a preset id cannot carry.
    Invalid { name: String },
}

/// Tree-sitter patterns that locate a struct field, constant, or enum variant
/// whose name is exactly `symbol`. `None` when this language has no member
/// patterns. A pattern that fails to compile is skipped by the caller.
pub fn member_patterns(language: &str, symbol: &str) -> Option<String> {
    let quoted = scm_string(symbol);
    let source = match language {
        "rust" => format!(
            r#"
            (const_item name: (identifier) @name (#eq? @name {quoted}))
            (static_item name: (identifier) @name (#eq? @name {quoted}))
            (enum_variant name: (identifier) @name (#eq? @name {quoted}))
            (field_declaration name: (field_identifier) @name (#eq? @name {quoted}))
            "#
        ),
        "javascript" => format!(
            r#"
            (public_field_definition name: (property_identifier) @name (#eq? @name {quoted}))
            (lexical_declaration
              (variable_declarator name: (identifier) @name (#eq? @name {quoted})))
            "#
        ),
        "typescript" | "tsx" => format!(
            r#"
            (public_field_definition name: (property_identifier) @name (#eq? @name {quoted}))
            (property_signature name: (property_identifier) @name (#eq? @name {quoted}))
            (enum_assignment name: (property_identifier) @name (#eq? @name {quoted}))
            (lexical_declaration
              (variable_declarator name: (identifier) @name (#eq? @name {quoted})))
            "#
        ),
        "python" => format!(
            r#"
            (assignment left: (identifier) @name (#eq? @name {quoted}))
            "#
        ),
        "swift" => format!(
            r#"
            (property_declaration
              (value_binding_pattern (simple_identifier) @name)
              (#eq? @name {quoted}))
            (enum_entry (simple_identifier) @name (#eq? @name {quoted}))
            "#
        ),
        "c" | "cpp" | "objc" => format!(
            r#"
            (enumerator name: (identifier) @name (#eq? @name {quoted}))
            (field_declaration (field_identifier) @name (#eq? @name {quoted}))
            "#
        ),
        _ => return None,
    };
    Some(source)
}

fn scm_string(value: &str) -> String {
    let mut out = String::from("\"");
    for ch in value.chars() {
        match ch {
            '\\' | '"' => {
                out.push('\\');
                out.push(ch);
            }
            '\n' => out.push_str("\\n"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}
