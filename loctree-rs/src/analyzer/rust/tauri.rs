//! Tauri plugin detection and command parsing.
//!
//! Handles detection of `#[command(root = "crate")]` plugin commands
//! and inference of plugin identifiers from file paths.

use regex::Regex;

/// Extract plugin name from command attribute if it has `root = "crate"`.
///
/// For Tauri plugin commands, the attribute contains `root = "crate"` which indicates
/// this is a plugin command. In this case, we attempt to extract the plugin name from
/// the file path (the crate/module name).
///
/// Returns Some(plugin_name) if `root = "crate"` is present, None otherwise.
pub(super) fn extract_plugin_name(attr_raw: &str) -> Option<String> {
    let inner = attr_raw
        .trim()
        .trim_start_matches('(')
        .trim_end_matches(')')
        .trim();

    if inner.is_empty() {
        return None;
    }

    // Check if root = "crate" is present
    for part in inner.split(',') {
        let trimmed = part.trim();
        if let Some((key, raw_val)) = trimmed.split_once('=') {
            let key = key.trim();
            let val = raw_val.trim().trim_matches(['"', '\'']).to_string();
            if key == "root" && val == "crate" {
                // This is a plugin command - we'll need to determine plugin name
                // from the file path during post-processing. Return a placeholder.
                // The actual plugin name will be inferred from the crate structure.
                return Some(String::new());
            }
        }
    }

    None
}

/// Extract plugin identifier from file content or path.
///
/// Tries multiple strategies:
/// 1. File-level attribute `#![plugin(identifier = "window")]` (test fixtures)
/// 2. Path-based inference from `tauri-plugin-XXX` crate names
/// 3. Path-based inference from `plugins/XXX/` directory structure
///
/// Returns Some(identifier) if found, None otherwise.
pub(super) fn extract_plugin_identifier(content: &str, relative_path: &str) -> Option<String> {
    // Strategy 1: Match #![plugin(identifier = "...")]
    if let Ok(re) =
        Regex::new(r#"(?m)^#!\s*\[\s*plugin\s*\(\s*identifier\s*=\s*"([^"]+)"\s*\)\s*\]"#)
        && let Some(caps) = re.captures(content)
        && let Some(m) = caps.get(1)
    {
        return Some(m.as_str().to_string());
    }

    // Strategy 2: Infer from path containing "tauri-plugin-XXX"
    // Examples: tauri-plugin-window/src/lib.rs → "window"
    //           crates/tauri-plugin-dialog/src/commands.rs → "dialog"
    if let Ok(re) = Regex::new(r"tauri-plugin-([a-z][a-z0-9_-]*)")
        && let Some(caps) = re.captures(relative_path)
        && let Some(m) = caps.get(1)
    {
        return Some(m.as_str().replace('-', "_"));
    }

    // Strategy 3: Infer from plugins/XXX/ directory structure
    // Examples: plugins/window/src/lib.rs → "window"
    //           src-tauri/plugins/dialog/src/commands.rs → "dialog"
    if let Ok(re) = Regex::new(r"plugins/([a-z][a-z0-9_-]*)/")
        && let Some(caps) = re.captures(relative_path)
        && let Some(m) = caps.get(1)
    {
        return Some(m.as_str().replace('-', "_"));
    }

    // Strategy 4: Infer from */src/XXX/plugin.rs pattern (Tauri core repo structure)
    // Examples: crates/tauri/src/path/plugin.rs → "path"
    //           crates/tauri/src/window/plugin.rs → "window"
    //           crates/tauri/src/menu/plugin.rs → "menu"
    if (relative_path.ends_with("/plugin.rs") || relative_path.ends_with("\\plugin.rs"))
        && let Ok(re) = Regex::new(r"/([a-z][a-z0-9_-]*)/plugin\.rs$")
        && let Some(caps) = re.captures(relative_path)
        && let Some(m) = caps.get(1)
    {
        return Some(m.as_str().replace('-', "_"));
    }

    None
}

/// Which invocation argument names the generated command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WrapperArgs {
    /// The `n`-th top-level argument (`cmd!(get_user, User)` with
    /// `($name:ident, $ty:ty)` binds index 0).
    Positional(usize),
    /// Every top-level argument (`$($name:ident),*`).
    Every,
}

/// Top-level comma-separated pieces of `inner` (delimiters and strings
/// keep their commas).
fn split_top_level(inner: &str) -> Vec<&str> {
    let bytes = inner.as_bytes();
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            b'"' => {
                i += 1;
                while i < bytes.len() && bytes[i] != b'"' {
                    if bytes[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
            }
            b',' if depth == 0 => {
                parts.push(&inner[start..i]);
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    if start <= inner.len() && !inner[start.min(inner.len())..].trim().is_empty() {
        parts.push(&inner[start..]);
    }
    parts
}

/// How a matcher binds `$var`: positionally, or as the only metavariable of
/// a `$( ... )` repetition.
fn matcher_binding(matcher_inner: &str, var: &str) -> Option<WrapperArgs> {
    let needle = format!("${var}:");
    for (index, part) in split_top_level(matcher_inner).iter().enumerate() {
        let part = part.trim();
        if !part.contains(&needle) {
            continue;
        }
        if part.starts_with("$(") {
            // `$($name:ident),*` — the repetition must bind nothing else.
            return (part.matches('$').count() == 2).then_some(WrapperArgs::Every);
        }
        return Some(WrapperArgs::Positional(index));
    }
    None
}

/// Top-level comma-separated argument groups of a macro invocation's
/// token tree. The outer delimiters and the commas themselves are
/// anonymous tokens and never enter a group.
fn invocation_argument_groups(args: tree_sitter::Node<'_>) -> Vec<Vec<tree_sitter::Node<'_>>> {
    let mut groups: Vec<Vec<tree_sitter::Node<'_>>> = vec![Vec::new()];
    let mut cursor = args.walk();
    for child in args.children(&mut cursor) {
        if child.is_named() {
            if let Some(last) = groups.last_mut() {
                last.push(child);
            }
        } else if child.kind() == "," {
            groups.push(Vec::new());
        }
    }
    while groups.last().is_some_and(|group| group.is_empty()) {
        groups.pop();
    }
    groups
}

/// Only macro rules that bind a metavariable used as the annotated function
/// name contribute command handlers. The metavariable may be bound at any
/// top-level position of the matcher or through a `$($name:ident),*`
/// repetition; the invocation contributes the matching argument(s).
pub(super) fn collect_wrapped_handlers(
    source: &str,
    plugin: Option<&str>,
    out: &mut Vec<crate::types::CommandRef>,
) {
    if !source.contains("macro_rules") || !source.contains("command") {
        return;
    }
    let mut parser = tree_sitter::Parser::new();
    if parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .is_err()
    {
        return;
    }
    let Some(tree) = parser.parse(source, None) else {
        return;
    };
    static COMMAND: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(
        r"#\s*\[\s*tauri\s*::\s*command\s*(\([^)]*\))?\s*\]\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn\s+\$(\w+)").unwrap()
    });
    let mut wrappers: Vec<(&str, std::ops::Range<usize>, &str, WrapperArgs)> = Vec::new();
    let mut pending = vec![tree.root_node()];
    while let Some(node) = pending.pop() {
        let mut children = node.walk();
        if node.kind() == "macro_definition" {
            let Some(name) = node.child_by_field_name("name") else {
                continue;
            };
            for rule in node
                .named_children(&mut children)
                .filter(|n| n.kind() == "macro_rule")
            {
                let (Some(left), Some(right)) = (
                    rule.child_by_field_name("left"),
                    rule.child_by_field_name("right"),
                ) else {
                    continue;
                };
                let matcher = &source[left.byte_range()];
                let matcher_inner = matcher
                    .strip_prefix(['(', '[', '{'])
                    .and_then(|rest| rest.strip_suffix([')', ']', '}']))
                    .unwrap_or(matcher);
                let body = &source[right.byte_range()];
                let masked =
                    crate::semantic::rust::strip_comments(&super::strip_string_spans(body));
                if let Some(command) = COMMAND.captures(&masked)
                    && let Some(args) = matcher_binding(matcher_inner, &command[2])
                {
                    let attr = command.get(1).map(|m| &body[m.range()]).unwrap_or("");
                    let scope = node
                        .parent()
                        .map(|n| n.byte_range())
                        .unwrap_or(0..source.len());
                    wrappers.push((&source[name.byte_range()], scope, attr, args));
                }
            }
        } else if node.kind() == "macro_invocation" {
            let Some(callee) = node.child_by_field_name("macro") else {
                continue;
            };
            let Some((_, _, attr, binding)) = wrappers.iter().rev().find(|(name, scope, _, _)| {
                *name == &source[callee.byte_range()] && scope.contains(&node.start_byte())
            }) else {
                continue;
            };
            let Some(args) = node
                .named_children(&mut children)
                .find(|n| n.kind() == "token_tree")
            else {
                continue;
            };
            let groups = invocation_argument_groups(args);
            let selected: Vec<Vec<tree_sitter::Node<'_>>> = match binding {
                WrapperArgs::Positional(index) => {
                    groups.into_iter().nth(*index).into_iter().collect()
                }
                WrapperArgs::Every => groups,
            };
            for group in selected {
                let [ident] = group.as_slice() else {
                    continue;
                };
                if ident.kind() != "identifier" {
                    continue;
                }
                let name = &source[ident.byte_range()];
                let line = ident.start_position().row + 1;
                if !out.iter().any(|c| c.name == name && c.line == line) {
                    out.push(crate::types::CommandRef {
                        name: name.into(),
                        exposed_name: Some(super::exposed_command_name(attr, name)),
                        line,
                        generic_type: super::extract_rename_all_tag(attr),
                        payload: None,
                        unconfirmed_import: false,
                        plugin_name: extract_plugin_name(attr)
                            .and_then(|_| plugin.map(str::to_owned)),
                    });
                }
            }
        } else {
            let children: Vec<_> = node.named_children(&mut children).collect();
            pending.extend(children.into_iter().rev());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrappers_keep_exposed_name_and_invocation_line() {
        let source = r#"macro_rules! wrap { ($name:ident) => { #[tauri::command(rename = "public")] fn $name() {} }; }
wrap!(first);
other!(ignored);"#;
        let mut handlers = Vec::new();
        collect_wrapped_handlers(source, None, &mut handlers);
        assert_eq!(handlers.len(), 1);
        assert_eq!(handlers[0].name, "first");
        assert_eq!(handlers[0].exposed_name.as_deref(), Some("public"));
        assert_eq!(handlers[0].line, 2);
    }

    #[test]
    fn wrappers_bind_positionally_not_just_first_argument() {
        let source = r#"macro_rules! wrap { ($ty:ty, $name:ident) => { #[tauri::command] fn $name() {} }; }
wrap!(User, get_user);"#;
        let mut handlers = Vec::new();
        collect_wrapped_handlers(source, None, &mut handlers);
        assert_eq!(handlers.len(), 1);
        assert_eq!(handlers[0].name, "get_user");
        assert_eq!(handlers[0].line, 2);
    }

    #[test]
    fn wrappers_expand_ident_repetitions() {
        let source = r#"macro_rules! wrap { ($($name:ident),* $(,)?) => { $(#[tauri::command] fn $name() {})* }; }
wrap!(alpha, beta, gamma);"#;
        let mut handlers = Vec::new();
        collect_wrapped_handlers(source, None, &mut handlers);
        let names: Vec<&str> = handlers.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(names, ["alpha", "beta", "gamma"]);
    }

    #[test]
    fn wrappers_ignore_repetitions_binding_more_than_the_name() {
        // `$($name:ident: $ty:ty),*` binds two metavariables per element;
        // which argument is the command name is no longer decidable.
        let source = r#"macro_rules! wrap { ($($name:ident: $ty:ty),*) => { $(#[tauri::command] fn $name(_: $ty) {})* }; }
wrap!(alpha: A, beta: B);"#;
        let mut handlers = Vec::new();
        collect_wrapped_handlers(source, None, &mut handlers);
        assert!(handlers.is_empty());
    }

    #[test]
    fn test_extract_plugin_name_with_root_crate() {
        assert!(extract_plugin_name(r#"(root = "crate")"#).is_some());
        assert!(extract_plugin_name(r#"(root = "crate", rename = "foo")"#).is_some());
    }

    #[test]
    fn test_extract_plugin_name_without_root() {
        assert!(extract_plugin_name("").is_none());
        assert!(extract_plugin_name(r#"(rename = "foo")"#).is_none());
    }

    #[test]
    fn test_extract_plugin_identifier_from_attribute() {
        let content = r#"#![plugin(identifier = "window")]"#;
        assert_eq!(
            extract_plugin_identifier(content, "some/path.rs"),
            Some("window".to_string())
        );
    }

    #[test]
    fn test_extract_plugin_identifier_from_tauri_plugin_path() {
        assert_eq!(
            extract_plugin_identifier("", "tauri-plugin-window/src/lib.rs"),
            Some("window".to_string())
        );
        assert_eq!(
            extract_plugin_identifier("", "crates/tauri-plugin-dialog/src/commands.rs"),
            Some("dialog".to_string())
        );
    }

    #[test]
    fn test_extract_plugin_identifier_from_plugins_dir() {
        assert_eq!(
            extract_plugin_identifier("", "plugins/window/src/lib.rs"),
            Some("window".to_string())
        );
        assert_eq!(
            extract_plugin_identifier("", "src-tauri/plugins/dialog/src/commands.rs"),
            Some("dialog".to_string())
        );
    }

    #[test]
    fn test_extract_plugin_identifier_hyphen_to_underscore() {
        assert_eq!(
            extract_plugin_identifier("", "tauri-plugin-my-plugin/src/lib.rs"),
            Some("my_plugin".to_string())
        );
    }

    #[test]
    fn test_extract_plugin_identifier_none() {
        assert_eq!(extract_plugin_identifier("", "src/main.rs"), None);
    }

    #[test]
    fn test_extract_plugin_identifier_from_plugin_rs_pattern() {
        // Strategy 4: Tauri core repo pattern */src/XXX/plugin.rs
        assert_eq!(
            extract_plugin_identifier("", "crates/tauri/src/path/plugin.rs"),
            Some("path".to_string())
        );
        assert_eq!(
            extract_plugin_identifier("", "crates/tauri/src/window/plugin.rs"),
            Some("window".to_string())
        );
        assert_eq!(
            extract_plugin_identifier("", "crates/tauri/src/menu/plugin.rs"),
            Some("menu".to_string())
        );
        assert_eq!(
            extract_plugin_identifier("", "some/other/src/my-plugin/plugin.rs"),
            Some("my_plugin".to_string())
        );
    }
}
