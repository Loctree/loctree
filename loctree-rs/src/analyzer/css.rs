use crate::types::{FileAnalysis, ImportEntry, ImportKind, LocalSymbol};
use regex::Regex;
use std::sync::LazyLock;

use super::regexes::regex_css_import;

/// Tokens used to delimit blocks and declarations. Quoted values and comments
/// consume their own punctuation, so e.g. content: "}" cannot end a theme.
static CSS_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?s)/\*.*?(?:\*/|$)|"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|@?[\w-]+|[^\s]"#)
        .expect("valid CSS token regex")
});

fn theme_variables(content: &str) -> Vec<LocalSymbol> {
    let mut variables = Vec::new();
    if !content.contains("@theme") {
        return variables;
    }
    let starts: Vec<_> = std::iter::once(0)
        .chain(content.match_indices('\n').map(|(i, _)| i + 1))
        .collect();
    let mut blocks = Vec::new();
    let mut statement_start = true;
    let mut theme_header = false;
    let mut nesting = 0usize;
    let mut tokens = CSS_TOKEN
        .find_iter(content)
        .filter(|m| !m.as_str().starts_with("/*"))
        .peekable();
    while let Some(token) = tokens.next() {
        let text = token.as_str();
        match text {
            "(" | "[" => nesting += 1,
            ")" | "]" => nesting = nesting.saturating_sub(1),
            _ if nesting > 0 => {}
            "{" => {
                // Only the `@theme` block itself is a token scope: a nested
                // block (`@keyframes`/`@media` inside `@theme`) never
                // declares theme tokens (depth control from claude 29e39bb1).
                blocks.push(theme_header);
                statement_start = true;
                theme_header = false;
            }
            "}" | ";" => {
                if text == "}" {
                    blocks.pop();
                }
                statement_start = true;
                theme_header = false;
            }
            _ => {
                if statement_start {
                    theme_header = text == "@theme";
                    if blocks.last() == Some(&true) && text.starts_with("--") && text.len() > 2 {
                        // Namespace resets (`--color-*: initial`) are tokens;
                        // the tokenizer splits off the trailing `*`.
                        let mut name = text.to_owned();
                        if tokens.peek().is_some_and(|next| next.as_str() == "*") {
                            tokens.next();
                            name.push('*');
                        }
                        if tokens.peek().is_some_and(|next| next.as_str() == ":") {
                            let line = starts.partition_point(|start| *start <= token.start());
                            let original = &content[starts[line - 1]
                                ..starts.get(line).copied().unwrap_or(content.len())];
                            variables.push(LocalSymbol {
                                name,
                                kind: "style_variable".to_owned(),
                                line: Some(line),
                                context: original.trim().to_owned(),
                                is_exported: false,
                            });
                        }
                    }
                }
                statement_start = false;
            }
        }
    }
    variables
}

pub(crate) fn analyze_css_file(content: &str, relative: String) -> FileAnalysis {
    let mut analysis = FileAnalysis::new(relative);
    for caps in regex_css_import().captures_iter(content) {
        let source = caps.get(1).map(|m| m.as_str()).unwrap_or("").to_string();
        analysis
            .imports
            .push(ImportEntry::new(source, ImportKind::Static));
    }

    analysis.local_symbols = theme_variables(content);
    analysis
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emits_only_declarations_directly_inside_theme_blocks() {
        let css = r#"/* @theme { --fake: a; } */
@theme inline {
    --color-brand: red; /* } */
    --color-*: initial;
    @keyframes spin { from { --nested: "}; --fake: b;"; } }
    @media (dark) { --also-nested: blue; }
}
:root { --outside: green; }
"@theme" { --also-outside: x; }
"#;
        let analysis = analyze_css_file(css, "app.css".into());
        let vars: Vec<_> = analysis
            .local_symbols
            .iter()
            .map(|s| (s.name.as_str(), s.kind.as_str(), s.line))
            .collect();
        // Depth control (claude 29e39bb1): a variable inside a nested block
        // (`@keyframes`/`@media` within `@theme`) is never a theme token;
        // namespace resets like `--color-*: initial` are.
        assert_eq!(
            vars,
            [
                ("--color-brand", "style_variable", Some(3)),
                ("--color-*", "style_variable", Some(4))
            ]
        );
    }

    #[test]
    fn parses_css_imports() {
        let content = r#"
        @import "base.css";
        @import url("theme.css");
        "#;
        let analysis = analyze_css_file(content, "styles/main.css".to_string());
        assert_eq!(analysis.imports.len(), 2);
        assert_eq!(analysis.imports[0].source, "base.css");
        assert_eq!(analysis.imports[1].source, "theme.css");
    }
}
